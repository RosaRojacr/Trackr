use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};
use uuid::Uuid;

use crate::{
    herdr::{Herdr, HerdrError},
    maintenance::{self, MaintenanceError, MaintenanceState},
    presence,
    questions::{self, Question, QuestionAnswer, QuestionSource, QuestionStatus},
    routing::{
        self, Configuration, Connection, Decision as ConnectionDecision, DecisionControl,
        Generation, SaveBody,
    },
    store,
    types::{
        AfkTaskDeletion, AgenticLoopPattern, AskUserMessage, AskUserPrompt, AssignContextSpace,
        CleanupCompletedResponse, ControlManagedAgent, CreateManagedAgent, CreateTask, CreateTaskList, ExecutionState,
        HumanOutcome, LoopProgress, ManagedAgent, ManagedAgentList, Project, ProjectParallelism,
        QueueState, ReorderTasks, Status, Task, TaskConfig, TaskExecutionActivity, TaskKind,
        TaskList, TaskStatusResult, UpdateManagedAgent, UpdateTask, UserMode, UserPresence,
    },
    usage::UsageGuard,
    workflow::{
        self, Action, Completion, Control, Operation, RevisionInput, StartInput, Workflow,
        WorkflowDefinition, WorkflowError, WorkflowRun,
    },
};

pub type ExecutionFuture = Pin<Box<dyn Future<Output = ExecutionResult> + Send>>;
pub type CloseFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;
pub type ModelChangeFuture = Pin<Box<dyn Future<Output = Result<(), QueueError>> + Send>>;
/// Some(revision) is an authenticated observation of an absent, unenrolled root.
pub type RosterFuture = Pin<Box<dyn Future<Output = Result<Option<u64>, String>> + Send>>;

#[derive(Clone)]
pub struct Cancellation(watch::Receiver<bool>);
impl Cancellation {
    pub(crate) fn new(receiver: watch::Receiver<bool>) -> Self {
        Self(receiver)
    }
    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }
    pub async fn cancelled(&mut self) {
        if !self.is_cancelled() {
            let _ = self.0.wait_for(|cancelled| *cancelled).await;
        }
    }
}

/// Quota suspension at managed dispatch boundaries or the shared native root/child
/// gate. Earlier calls/tools may still drain; manual-only pauses do not count.
#[derive(Clone, Copy, Debug, Default)]
pub struct UsageWait {
    pub completed: Duration,
    pub started: Option<tokio::time::Instant>,
}
impl UsageWait {
    pub fn elapsed(self) -> Duration {
        self.completed + self.started.map_or(Duration::ZERO, |since| since.elapsed())
    }
}

/// A live wait clock extends execution timeouts without interrupting active calls.
pub(crate) async fn execution_timeout<F: Future>(
    deadline: tokio::time::Instant,
    usage_wait: impl Fn() -> Duration,
    future: F,
) -> Result<F::Output, ()> {
    tokio::pin!(future);
    loop {
        tokio::select! {
            biased;
            result = &mut future => return Ok(result),
            _ = tokio::time::sleep_until(deadline + usage_wait()) => {
                if tokio::time::Instant::now() >= deadline + usage_wait() {
                    return Err(());
                }
            }
        }
    }
}

pub trait TaskExecutor: Send + Sync {
    fn ready(&self) -> CloseFuture;
    fn verify_project(&self, _project: Uuid) -> CloseFuture {
        self.ready()
    }
    fn provision(&self, _task: Task) -> CloseFuture {
        Box::pin(async { Ok(()) })
    }
    fn release(&self, _task: Task) -> CloseFuture {
        Box::pin(async { Ok(()) })
    }
    /// Observe only previously enrolled physical runtimes. Implementations with
    /// no native runtime ledger have no external exits to synchronize.
    fn observe_native_exits(&self, _project: Uuid) -> CloseFuture {
        Box::pin(async { Ok(()) })
    }
    fn reconcile_managed_agent(&self, _agent: ManagedAgent) -> RosterFuture {
        // Executors without a native inventory cannot declare an owner absent.
        Box::pin(async { Ok(None) })
    }
    fn provision_managed_agent(&self, _agent: ManagedAgent) -> CloseFuture {
        Box::pin(async { Err("Named agent provisioning is unavailable.".into()) })
    }
    fn release_managed_agent(&self, _project: Uuid, _owner: Uuid) -> CloseFuture {
        Box::pin(async { Err("Named agent cleanup is unavailable.".into()) })
    }
    fn force_release_slot(&self, _project: Uuid, _slot: String, _runtime: Uuid) -> CloseFuture {
        Box::pin(async { Err("Exact owned runtime deletion is unavailable.".into()) })
    }
    fn select_managed_model(
        &self,
        _project: Uuid,
        _owner: Uuid,
        _model: String,
    ) -> ModelChangeFuture {
        Box::pin(async {
            Err(QueueError::Unavailable(
                "Context-preserving native model selection is unavailable.".into(),
            ))
        })
    }
    fn execute(&self, task: Task, cancellation: Cancellation) -> ExecutionFuture;
    fn cancel(&self, task: Task) -> CloseFuture;
    fn execute_dialog(&self, _task: Task, _cancellation: Cancellation) -> ExecutionFuture {
        Box::pin(async { ExecutionResult::failure("Ask User is unavailable.") })
    }
    fn cancel_dialog(&self, _task: Task) -> CloseFuture {
        Box::pin(async { Ok(()) })
    }
    fn ask_user_prompt(&self, _task: Uuid) -> Option<AskUserPrompt> {
        None
    }
    fn ask_user_messages(&self, _task: Uuid) -> Vec<AskUserMessage> {
        Vec::new()
    }
    fn ask_user_status(&self, _task: Uuid) -> Option<String> {
        None
    }
    fn generate_list(
        &self,
        _input: CreateTaskList,
        _project_id: Uuid,
        _cancellation: Cancellation,
    ) -> ExecutionFuture {
        Box::pin(async { ExecutionResult::failure("Orchestration is unavailable.") })
    }
    fn stop_provisioning(&self) {}
    fn close(&self) -> CloseFuture;
    fn close_project(&self, _project: Uuid) -> CloseFuture {
        Box::pin(async { Ok(()) })
    }
    fn subtask_snapshot(&self, _task: Uuid) -> Option<Vec<String>> {
        None
    }
    fn loop_progress_snapshot(&self, _task: Uuid) -> Option<LoopProgress> {
        None
    }
    fn execution_activity_snapshot(&self, _task: &Task) -> Option<TaskExecutionActivity> {
        None
    }
    fn usage_wait(&self, _task: Uuid) -> UsageWait {
        UsageWait::default()
    }
    fn set_dispatch_paused(&self, _project: Uuid, _paused: bool) {}
    fn set_agent_paused(&self, _project: Uuid, _agent: Uuid, _paused: bool) {}
    fn dispatch_paused(&self, _project: Uuid) -> bool {
        false
    }
    fn clear_task(&self, _task: Uuid, _expected_attempt: Option<Uuid>) {}
}
pub type Executor = Arc<dyn TaskExecutor>;

/// Classification is assigned at the operation boundary, never inferred from diagnostics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FailureKind {
    Task,
    Operational,
    Budget,
    HumanDeferred,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecutionResult {
    pub success: bool,
    pub output: String,
    pub error: Option<String>,
    pub subtasks: Vec<String>,
    pub generated_tasks: Vec<CreateTask>,
    /// False prevents a database mutation until ownership cleanup can be completed.
    pub cleanup_complete: bool,
    pub retry: bool,
    pub failure_kind: FailureKind,
    pub loop_complete: Option<bool>,
}
impl ExecutionResult {
    pub fn success(output: impl Into<String>) -> Self {
        Self {
            success: true,
            output: output.into(),
            error: None,
            subtasks: Vec::new(),
            generated_tasks: Vec::new(),
            cleanup_complete: true,
            retry: false,
            failure_kind: FailureKind::Task,
            loop_complete: None,
        }
    }
    pub fn failure(error: impl Into<String>) -> Self {
        Self {
            success: false,
            output: String::new(),
            error: Some(error.into()),
            subtasks: Vec::new(),
            cleanup_complete: true,
            generated_tasks: Vec::new(),
            retry: false,
            failure_kind: FailureKind::Task,
            loop_complete: None,
        }
    }
    pub fn operational_failure(error: impl Into<String>) -> Self {
        Self {
            failure_kind: FailureKind::Operational,
            ..Self::failure(error)
        }
    }
    pub fn budget_failure(error: impl Into<String>) -> Self {
        Self {
            failure_kind: FailureKind::Budget,
            ..Self::failure(error)
        }
    }
    pub fn human_deferred(error: impl Into<String>) -> Self {
        Self {
            failure_kind: FailureKind::HumanDeferred,
            ..Self::failure(error)
        }
    }
    pub fn cleanup_failure(error: impl Into<String>) -> Self {
        Self {
            cleanup_complete: false,
            failure_kind: FailureKind::Operational,
            ..Self::failure(error)
        }
    }
    pub fn retry(error: impl Into<String>) -> Self {
        Self {
            retry: true,
            failure_kind: FailureKind::Operational,
            ..Self::failure(error)
        }
    }
    pub fn with_loop_complete(mut self, complete: bool) -> Self {
        self.loop_complete = Some(complete);
        self
    }
    pub fn with_subtasks(mut self, subtasks: Vec<String>) -> Self {
        self.subtasks = subtasks;
        self
    }
    pub fn with_generated_tasks(mut self, tasks: Vec<CreateTask>) -> Self {
        self.generated_tasks = tasks;
        self
    }
}

#[derive(Debug, thiserror::Error)]
pub enum QueueError {
    #[error(transparent)]
    Store(#[from] store::StoreError),
    #[error(transparent)]
    Herdr(#[from] HerdrError),
    #[error(transparent)]
    Workflow(#[from] WorkflowError),
    #[error(transparent)]
    Maintenance(#[from] MaintenanceError),
    #[error("{0}")]
    Unavailable(String),
}

type Reply<T> = oneshot::Sender<Result<T, QueueError>>;
enum Request {
    Playing(bool, Reply<QueueState>),
    Parallelism(ProjectParallelism, Reply<Project>),
    PresenceChanged(Reply<()>),
    MaintenanceChanged(Reply<()>),
    Create(CreateTask, Herdr, Reply<Task>),
    Duplicate(Uuid, Reply<Task>),
    Reorder(ReorderTasks, Reply<TaskList>),
    GenerateList(CreateTaskList, Herdr, Reply<TaskList>),
    Update(Uuid, UpdateTask, Herdr, Reply<Task>),
    Status(Uuid, Status, Reply<TaskStatusResult>),
    Delete(Uuid, Reply<()>),
    CleanupCompleted(Reply<CleanupCompletedResponse>),
    AnswerQuestion(Uuid, QuestionAnswer, Reply<Question>),
    AssignContextSpace(Uuid, AssignContextSpace, Reply<Task>),
    UnassignContextSpace(Uuid, Uuid, Reply<Task>),
    ManagedAgents(Reply<ManagedAgentList>),
    ManagedAgent(Uuid, Reply<ManagedAgent>),
    CreateManagedAgent(CreateManagedAgent, Herdr, Reply<ManagedAgent>),
    UpdateManagedAgent(Uuid, UpdateManagedAgent, Reply<ManagedAgent>),
    ControlManagedAgent(Uuid, ControlManagedAgent, Reply<ManagedAgent>),
    DeleteManagedAgent(Uuid, Reply<()>),
    DeleteOwnedRuntime(String, Uuid, Reply<()>),
    Shutdown(Reply<()>),
    Workflows(Reply<Vec<Workflow>>),
    Workflow(Uuid, Reply<Workflow>),
    CreateWorkflow(WorkflowDefinition, Reply<Workflow>),
    ReviseWorkflow(Uuid, RevisionInput, Reply<Workflow>),
    DeleteWorkflow(Uuid, Reply<()>),
    StartWorkflow(Uuid, StartInput, Reply<WorkflowRun>),
    WorkflowRuns(Reply<Vec<WorkflowRun>>),
    WorkflowRun(Uuid, Reply<WorkflowRun>),
    ControlWorkflow(Uuid, Control, Reply<WorkflowRun>),
    CompleteWorkflow(Uuid, Completion, Reply<WorkflowRun>),
    Connections(Reply<Vec<Connection>>),
    Connection(Uuid, Reply<Connection>),
    SaveConnection(Option<Uuid>, SaveBody, Reply<Connection>),
    DeleteConnection(Uuid, Reply<()>),
    GenerateConnection(Configuration, Reply<Generation>),
    ConnectionGeneration(Uuid, Reply<Generation>),
    ConnectionGenerations(Reply<Vec<Generation>>),
    CancelConnectionGeneration(Uuid, Reply<Generation>),
    ConnectionDecisions(Reply<Vec<ConnectionDecision>>),
    ResolveConnectionDecision(Uuid, String, Reply<ConnectionDecision>),
    ControlConnectionDecision(Uuid, DecisionControl, Reply<ConnectionDecision>),
}

impl Request {
    fn reject(self, error: QueueError) {
        macro_rules! reply {
            ($reply:ident) => {
                let _ = $reply.send(Err(error));
            };
        }
        match self {
            Self::Playing(_, r) => {
                reply!(r);
            }
            Self::Parallelism(_, r) => {
                reply!(r);
            }
            Self::CleanupCompleted(r) => {
                reply!(r);
            }
            Self::PresenceChanged(r)
            | Self::MaintenanceChanged(r)
            | Self::Delete(_, r)
            | Self::DeleteManagedAgent(_, r)
            | Self::DeleteOwnedRuntime(_, _, r)
            | Self::Shutdown(r)
            | Self::DeleteWorkflow(_, r)
            | Self::DeleteConnection(_, r) => {
                reply!(r);
            }
            Self::Create(_, _, r)
            | Self::Duplicate(_, r)
            | Self::Update(_, _, _, r)
            | Self::AssignContextSpace(_, _, r)
            | Self::UnassignContextSpace(_, _, r) => {
                reply!(r);
            }
            Self::Reorder(_, r) | Self::GenerateList(_, _, r) => {
                reply!(r);
            }
            Self::Status(_, _, r) => {
                reply!(r);
            }
            Self::AnswerQuestion(_, _, r) => {
                reply!(r);
            }
            Self::ManagedAgents(r) => {
                reply!(r);
            }
            Self::ManagedAgent(_, r)
            | Self::CreateManagedAgent(_, _, r)
            | Self::UpdateManagedAgent(_, _, r)
            | Self::ControlManagedAgent(_, _, r) => {
                reply!(r);
            }
            Self::Workflows(r) => {
                reply!(r);
            }
            Self::Workflow(_, r) | Self::CreateWorkflow(_, r) | Self::ReviseWorkflow(_, _, r) => {
                reply!(r);
            }
            Self::StartWorkflow(_, _, r)
            | Self::WorkflowRun(_, r)
            | Self::ControlWorkflow(_, _, r)
            | Self::CompleteWorkflow(_, _, r) => {
                reply!(r);
            }
            Self::WorkflowRuns(r) => {
                reply!(r);
            }
            Self::Connections(r) => {
                reply!(r);
            }
            Self::Connection(_, r) | Self::SaveConnection(_, _, r) => {
                reply!(r);
            }
            Self::GenerateConnection(_, r)
            | Self::ConnectionGeneration(_, r)
            | Self::CancelConnectionGeneration(_, r) => {
                reply!(r);
            }
            Self::ConnectionGenerations(r) => {
                reply!(r);
            }
            Self::ConnectionDecisions(r) => {
                reply!(r);
            }
            Self::ResolveConnectionDecision(_, _, r) | Self::ControlConnectionDecision(_, _, r) => {
                reply!(r);
            }
        }
    }
}
#[derive(Clone)]
pub struct QueueRunner {
    requests: mpsc::Sender<Request>,
    state: watch::Receiver<QueueState>,
    executor: Executor,
    shutdown_ack: Arc<AtomicBool>,
}

#[derive(Clone)]
pub struct ProjectQueues {
    database: PathBuf,
    executor: Executor,
    usage: UsageGuard,
    playback: crate::idle_inhibit::Playback,
    // None is a cleanly closed project; only explicit Ready reconciliation may reopen it.
    queues: Arc<Mutex<HashMap<Uuid, Option<QueueRunner>>>>,
    stopping: Arc<AtomicBool>,
    shutdown_complete: Arc<tokio::sync::Mutex<bool>>,
    presence_update: Arc<tokio::sync::Mutex<()>>,
    maintenance_update: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ActiveKind {
    Automated,
    PromptUserToCompleteTask,
    AskUser,
}

struct Active {
    id: Uuid,
    task: Task,
    kind: ActiveKind,
    cancellation: watch::Sender<bool>,
    handle: Option<JoinHandle<ExecutionResult>>,
}
struct ActiveWorkflow {
    run_id: Uuid,
    attempt_id: Uuid,
    cancellation: watch::Sender<bool>,
    handle: Option<JoinHandle<ExecutionResult>>,
    task: Option<Task>,
    cleanup_incomplete: bool,
}
struct ActiveRouting {
    id: Uuid,
    generation: bool,
    cancellation: watch::Sender<bool>,
    handle: Option<JoinHandle<ExecutionResult>>,
    cancelled: bool,
    cleanup_incomplete: bool,
}
struct ActiveList {
    model: String,
    cancellation: watch::Sender<bool>,
    handle: Option<JoinHandle<ExecutionResult>>,
    reply: Option<Reply<TaskList>>,
}
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum CompletionOwner {
    Task(Uuid),
    Workflow(Uuid),
    Routing(Uuid),
}

struct PendingCompletion {
    result: ExecutionResult,
    received_at_ms: u64,
    retry_at: Option<tokio::time::Instant>,
    persistence_error: Option<String>,
}

struct Worker {
    database: PathBuf,
    project_id: Uuid,
    close_executor: bool,
    stopping: Arc<AtomicBool>,
    executor: Executor,
    state: QueueState,
    active: HashMap<Uuid, Active>,
    pending_completions: HashMap<CompletionOwner, PendingCompletion>,
    reconciled_completion_error: Option<String>,
    workflow_active: Option<ActiveWorkflow>,
    workflow_run: Option<Uuid>,
    deferred_workflow_wait: Option<ActiveWorkflow>,
    published: watch::Sender<QueueState>,
    shutdown_ack: Arc<AtomicBool>,
    playback: Option<crate::idle_inhibit::Lease>,
    routing_active: Option<ActiveRouting>,
    list_active: Option<ActiveList>,
    usage: UsageGuard,
    retry_tasks: HashSet<Uuid>,
    workflow_step_pending: bool,
    workflow_usage_completed: Duration,
}

impl QueueRunner {
    pub fn new(database: PathBuf, executor: Executor, usage: UsageGuard) -> Self {
        Self::new_with_close(
            database,
            executor,
            crate::types::DEFAULT_PROJECT_ID,
            true,
            usage,
            None,
            true,
            Arc::default(),
        )
    }

    pub fn new_in(
        database: PathBuf,
        executor: Executor,
        project_id: Uuid,
        usage: UsageGuard,
    ) -> Self {
        Self::new_with_close(database, executor, project_id, true, usage, None, true, Arc::default())
    }

    fn new_with_close(
        database: PathBuf,
        executor: Executor,
        project_id: Uuid,
        close_executor: bool,
        usage: UsageGuard,
        playback: Option<crate::idle_inhibit::Lease>,
        recover: bool,
        stopping: Arc<AtomicBool>,
    ) -> Self {
        let mut error = match store::list_in(&database, project_id) {
            Ok(tasks) => tasks
                .into_iter()
                .find(|task| {
                    task.native_source.is_none()
                        && task.status == Status::Doing
                        && task.execution_state == ExecutionState::Failed
                })
                .and_then(|task| task.execution_error),
            Err(_) => Some("Could not read the persisted execution queue.".into()),
        };
        let user_presence = presence::get(&database).unwrap_or_else(|failure| {
            error = Some(format!("Could not read user presence: {failure}"));
            UserPresence::default()
        });
        let maintenance = maintenance::get(&database).unwrap_or_else(|failure| {
            error = Some(format!("Could not read maintenance ownership: {failure}"));
            MaintenanceState::default()
        });
        let initial = QueueState {
            playing: false,
            user_presence,
            maintenance,
            active_task_ids: Vec::new(),
            error,
            ask_user_prompt: None,
            ask_user_messages: Vec::new(),
            ask_user_status: None,
            usage: usage.snapshot(),
        };
        let (published, state) = watch::channel(initial.clone());
        let (requests, receiver) = mpsc::channel(64);
        let shutdown_ack = Arc::<AtomicBool>::default();
        tokio::spawn(
            Worker {
                database,
                project_id,
                close_executor,
                stopping,
                executor: executor.clone(),
                state: initial,
                active: HashMap::new(),
                pending_completions: HashMap::new(),
                reconciled_completion_error: None,
                workflow_active: None,
                workflow_run: None,
                deferred_workflow_wait: None,
                routing_active: None,
                list_active: None,
                published,
                shutdown_ack: shutdown_ack.clone(),
                playback,
                usage,
                retry_tasks: HashSet::new(),
                workflow_step_pending: false,
                workflow_usage_completed: Duration::ZERO,
            }
            .run(receiver, recover),
        );
        Self {
            requests,
            state,
            executor,
            shutdown_ack,
        }
    }
    pub async fn state(&self) -> QueueState {
        self.with_dialog(self.state.borrow().clone())
    }
    fn with_dialog(&self, mut state: QueueState) -> QueueState {
        // Human interactions are exclusive. Never attribute one peer's dialogue to
        // another task merely because it was admitted first.
        let task = match state.active_task_ids.as_slice() {
            [id] => Some(*id),
            _ => None,
        };
        state.ask_user_prompt = task.and_then(|id| self.executor.ask_user_prompt(id));
        state.ask_user_messages = task
            .map(|id| self.executor.ask_user_messages(id))
            .unwrap_or_default();
        state.ask_user_status = task.and_then(|id| self.executor.ask_user_status(id));
        state
    }
    pub fn subtask_snapshot(&self, task: Uuid) -> Option<Vec<String>> {
        self.executor.subtask_snapshot(task)
    }
    pub fn loop_progress_snapshot(&self, task: Uuid) -> Option<LoopProgress> {
        self.executor.loop_progress_snapshot(task)
    }
    pub fn overlay_task_snapshots(&self, tasks: &mut [Task]) {
        for task in tasks {
            // Always replace incoming/stored projection data, including with null.
            task.execution_activity = if self.state.borrow().active_task_ids.contains(&task.id) {
                self.executor.execution_activity_snapshot(task)
            } else {
                None
            };
            if let Some(subtasks) = self.subtask_snapshot(task.id) {
                task.subtasks = subtasks;
            }
            if let Some(progress) = self.loop_progress_snapshot(task.id) {
                task.loop_progress = Some(progress);
            }
        }
    }
    async fn request<T>(&self, build: impl FnOnce(Reply<T>) -> Request) -> Result<T, QueueError> {
        let (reply, response) = oneshot::channel();
        self.requests
            .send(build(reply))
            .await
            .map_err(|_| self.unavailable())?;
        // Dropping this receiver never drops the worker's cancellation/cleanup future.
        response.await.map_err(|_| self.unavailable())?
    }
    fn unavailable(&self) -> QueueError {
        self.state
            .borrow()
            .error
            .clone()
            .map(QueueError::Unavailable)
            .unwrap_or_else(stopped)
    }
    pub async fn set_playing(&self, playing: bool) -> Result<QueueState, QueueError> {
        self.request(|reply| Request::Playing(playing, reply))
            .await
            .map(|state| self.with_dialog(state))
    }
    pub async fn control_parallelism(
        &self,
        input: ProjectParallelism,
    ) -> Result<Project, QueueError> {
        self.request(|reply| Request::Parallelism(input, reply))
            .await
    }
    pub async fn create(&self, input: CreateTask, herdr: Herdr) -> Result<Task, QueueError> {
        self.request(|reply| Request::Create(input, herdr, reply))
            .await
    }
    pub async fn duplicate(&self, id: Uuid) -> Result<Task, QueueError> {
        self.request(|reply| Request::Duplicate(id, reply)).await
    }
    pub async fn reorder(&self, input: ReorderTasks) -> Result<TaskList, QueueError> {
        self.request(|reply| Request::Reorder(input, reply)).await
    }
    pub async fn generate_list(
        &self,
        input: CreateTaskList,
        herdr: Herdr,
    ) -> Result<TaskList, QueueError> {
        self.request(|reply| Request::GenerateList(input, herdr, reply))
            .await
    }
    pub async fn update(
        &self,
        id: Uuid,
        input: UpdateTask,
        herdr: Herdr,
    ) -> Result<Task, QueueError> {
        self.request(|reply| Request::Update(id, input, herdr, reply))
            .await
    }
    pub async fn set_status(
        &self,
        id: Uuid,
        status: Status,
    ) -> Result<TaskStatusResult, QueueError> {
        self.request(|reply| Request::Status(id, status, reply))
            .await
    }
    pub async fn answer_question(
        &self,
        id: Uuid,
        answer: QuestionAnswer,
    ) -> Result<Question, QueueError> {
        self.request(|reply| Request::AnswerQuestion(id, answer, reply))
            .await
    }
    pub async fn delete(&self, id: Uuid) -> Result<(), QueueError> {
        self.request(|reply| Request::Delete(id, reply)).await
    }
    pub async fn cleanup_completed(&self) -> Result<CleanupCompletedResponse, QueueError> {
        self.request(Request::CleanupCompleted).await
    }
    pub async fn assign_context_space(
        &self,
        task_id: Uuid,
        input: AssignContextSpace,
    ) -> Result<Task, QueueError> {
        self.request(|reply| Request::AssignContextSpace(task_id, input, reply))
            .await
    }
    pub async fn unassign_context_space(
        &self,
        task_id: Uuid,
        context_space_id: Uuid,
    ) -> Result<Task, QueueError> {
        self.request(|reply| Request::UnassignContextSpace(task_id, context_space_id, reply))
            .await
    }
    pub async fn managed_agents(&self) -> Result<ManagedAgentList, QueueError> {
        self.request(Request::ManagedAgents).await
    }
    pub async fn managed_agent(&self, id: Uuid) -> Result<ManagedAgent, QueueError> {
        self.request(|reply| Request::ManagedAgent(id, reply)).await
    }
    pub async fn create_managed_agent(
        &self,
        input: CreateManagedAgent,
        herdr: Herdr,
    ) -> Result<ManagedAgent, QueueError> {
        self.request(|reply| Request::CreateManagedAgent(input, herdr, reply))
            .await
    }
    pub async fn update_managed_agent(
        &self,
        id: Uuid,
        input: UpdateManagedAgent,
    ) -> Result<ManagedAgent, QueueError> {
        self.request(|reply| Request::UpdateManagedAgent(id, input, reply))
            .await
    }
    pub async fn control_managed_agent(
        &self,
        id: Uuid,
        input: ControlManagedAgent,
    ) -> Result<ManagedAgent, QueueError> {
        self.request(|reply| Request::ControlManagedAgent(id, input, reply))
            .await
    }
    pub async fn delete_managed_agent(&self, id: Uuid) -> Result<(), QueueError> {
        self.request(|reply| Request::DeleteManagedAgent(id, reply))
            .await
    }
    pub(crate) async fn delete_owned_runtime(
        &self,
        slot: String,
        runtime: Uuid,
    ) -> Result<(), QueueError> {
        self.request(|reply| Request::DeleteOwnedRuntime(slot, runtime, reply))
            .await
    }
    pub async fn workflows(&self) -> Result<Vec<Workflow>, QueueError> {
        self.request(Request::Workflows).await
    }
    pub async fn workflow(&self, id: Uuid) -> Result<Workflow, QueueError> {
        self.request(|reply| Request::Workflow(id, reply)).await
    }
    pub async fn create_workflow(
        &self,
        definition: WorkflowDefinition,
    ) -> Result<Workflow, QueueError> {
        self.request(|reply| Request::CreateWorkflow(definition, reply))
            .await
    }
    pub async fn revise_workflow(
        &self,
        id: Uuid,
        input: RevisionInput,
    ) -> Result<Workflow, QueueError> {
        self.request(|reply| Request::ReviseWorkflow(id, input, reply))
            .await
    }
    pub async fn delete_workflow(&self, id: Uuid) -> Result<(), QueueError> {
        self.request(|reply| Request::DeleteWorkflow(id, reply))
            .await
    }
    pub async fn start_workflow(
        &self,
        id: Uuid,
        input: StartInput,
    ) -> Result<WorkflowRun, QueueError> {
        self.request(|reply| Request::StartWorkflow(id, input, reply))
            .await
    }
    pub async fn workflow_runs(&self) -> Result<Vec<WorkflowRun>, QueueError> {
        self.request(Request::WorkflowRuns).await
    }
    pub async fn workflow_run(&self, id: Uuid) -> Result<WorkflowRun, QueueError> {
        self.request(|reply| Request::WorkflowRun(id, reply)).await
    }
    pub async fn control_workflow(
        &self,
        id: Uuid,
        control: Control,
    ) -> Result<WorkflowRun, QueueError> {
        self.request(|reply| Request::ControlWorkflow(id, control, reply))
            .await
    }
    pub async fn complete_workflow(
        &self,
        id: Uuid,
        completion: Completion,
    ) -> Result<WorkflowRun, QueueError> {
        self.request(|reply| Request::CompleteWorkflow(id, completion, reply))
            .await
    }
    pub async fn connections(&self) -> Result<Vec<Connection>, QueueError> {
        self.request(Request::Connections).await
    }
    pub async fn connection(&self, id: Uuid) -> Result<Connection, QueueError> {
        self.request(|r| Request::Connection(id, r)).await
    }
    pub async fn save_connection(
        &self,
        id: Option<Uuid>,
        input: SaveBody,
    ) -> Result<Connection, QueueError> {
        self.request(|r| Request::SaveConnection(id, input, r))
            .await
    }
    pub async fn delete_connection(&self, id: Uuid) -> Result<(), QueueError> {
        self.request(|r| Request::DeleteConnection(id, r)).await
    }
    pub async fn generate_connection(
        &self,
        input: Configuration,
    ) -> Result<Generation, QueueError> {
        self.request(|r| Request::GenerateConnection(input, r))
            .await
    }
    pub async fn connection_generation(&self, id: Uuid) -> Result<Generation, QueueError> {
        self.request(|r| Request::ConnectionGeneration(id, r)).await
    }
    pub async fn connection_generations(&self) -> Result<Vec<Generation>, QueueError> {
        self.request(Request::ConnectionGenerations).await
    }
    pub async fn cancel_connection_generation(&self, id: Uuid) -> Result<Generation, QueueError> {
        self.request(|r| Request::CancelConnectionGeneration(id, r))
            .await
    }
    pub async fn connection_decisions(&self) -> Result<Vec<ConnectionDecision>, QueueError> {
        self.request(Request::ConnectionDecisions).await
    }
    pub async fn resolve_connection_decision(
        &self,
        id: Uuid,
        choice: String,
    ) -> Result<ConnectionDecision, QueueError> {
        self.request(|r| Request::ResolveConnectionDecision(id, choice, r))
            .await
    }
    pub async fn control_connection_decision(
        &self,
        id: Uuid,
        control: DecisionControl,
    ) -> Result<ConnectionDecision, QueueError> {
        self.request(|r| Request::ControlConnectionDecision(id, control, r))
            .await
    }
    pub async fn shutdown(&self) -> Result<(), QueueError> {
        if self.shutdown_ack.load(Ordering::Acquire) {
            return Ok(());
        }
        let result = self.request(Request::Shutdown).await;
        // A concurrent caller may observe the channel closing after the
        // worker durably acknowledged another request. No ACK means failure.
        if self.shutdown_ack.load(Ordering::Acquire) { Ok(()) } else { result }
    }
}

impl ProjectQueues {
    pub fn new(database: PathBuf, executor: Executor, usage: UsageGuard) -> Self {
        let playback = crate::idle_inhibit::Playback::default();
        let queues = Arc::new(Mutex::new(HashMap::new()));
        let stopping = Arc::<AtomicBool>::default();
        if let Ok((projects, _)) = store::projects(&database) {
            let mut known = queues.lock().expect("project queue lock");
            for project in projects {
                known.insert(
                    project.id,
                    Some(QueueRunner::new_with_close(
                        database.clone(),
                        executor.clone(),
                        project.id,
                        false,
                        usage.clone(),
                        Some(playback.lease()),
                        true,
                        stopping.clone(),
                    )),
                );
            }
        }
        Self {
            database,
            executor,
            queues,
            usage,
            playback,
            stopping,
            shutdown_complete: Arc::default(),
            presence_update: Arc::new(tokio::sync::Mutex::new(())),
            maintenance_update: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Backend-wide number of projects requesting managed playback/execution.
    pub fn subscribe_playback(&self) -> watch::Receiver<usize> {
        self.playback.subscribe()
    }

    pub fn maintenance_state(&self) -> Result<MaintenanceState, QueueError> {
        Ok(maintenance::get(&self.database)?)
    }

    pub async fn acquire_maintenance(
        &self,
        operation_id: Uuid,
    ) -> Result<MaintenanceState, QueueError> {
        self.update_maintenance(operation_id, true).await
    }

    pub async fn release_maintenance(
        &self,
        operation_id: Uuid,
    ) -> Result<MaintenanceState, QueueError> {
        self.update_maintenance(operation_id, false).await
    }

    async fn update_maintenance(
        &self,
        operation_id: Uuid,
        acquire: bool,
    ) -> Result<MaintenanceState, QueueError> {
        let queues = self.clone();
        // Keep the whole durable transition and fence serialized even if the HTTP
        // client disconnects. Replaying acquire fences again, not merely the write.
        tokio::spawn(async move {
            let _update = queues.maintenance_update.lock().await;
            let state = maintenance::set(&queues.database, operation_id, acquire)?;
            let actors: Vec<_> = queues
                .queues
                .lock()
                .expect("project queue lock")
                .values()
                .filter_map(Option::as_ref)
                .cloned()
                .collect();
            // A new actor registered after this snapshot reads the persisted hold
            // before startup/admission. Earlier actors acknowledge their complete
            // in-flight request before this barrier, making all owned scopes visible.
            let fences: Vec<_> = actors
                .into_iter()
                .map(|queue| {
                    tokio::spawn(async move { queue.request(Request::MaintenanceChanged).await })
                })
                .collect();
            let mut failure = None;
            for fence in fences {
                let result = fence.await.unwrap_or_else(|error| {
                    Err(QueueError::Unavailable(format!(
                        "Maintenance fence stopped unexpectedly: {error}"
                    )))
                });
                if let Err(error) = result {
                    failure.get_or_insert(error);
                }
            }
            match failure {
                Some(error) => Err(error),
                None => Ok(state),
            }
        })
        .await
        .map_err(|error| {
            QueueError::Unavailable(format!("Maintenance update stopped unexpectedly: {error}"))
        })?
    }

    /// One serialized, durable backend-wide update followed by each live ownership boundary.
    pub async fn set_user_presence(
        &self,
        presence: UserPresence,
    ) -> Result<UserPresence, QueueError> {
        let _update = self.presence_update.lock().await;
        presence::set(&self.database, presence)?;
        let queues: Vec<_> = self
            .queues
            .lock()
            .expect("project queue lock")
            .values()
            .filter_map(Option::as_ref)
            .cloned()
            .collect();
        // Enqueue every ownership boundary before awaiting any external cleanup.
        // Detached join handles still deliver notifications if the caller disconnects.
        let notifications: Vec<_> = queues
            .into_iter()
            .map(|queue| tokio::spawn(async move { queue.request(Request::PresenceChanged).await }))
            .collect();
        let mut failure = None;
        for notification in notifications {
            let result = notification.await.unwrap_or_else(|error| {
                Err(QueueError::Unavailable(format!(
                    "Presence reconciliation stopped unexpectedly: {error}"
                )))
            });
            if let Err(error) = result {
                failure.get_or_insert(error);
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(presence),
        }
    }

    pub fn for_project(&self, project_id: Uuid) -> Result<QueueRunner, QueueError> {
        store::require_project(&self.database, project_id)?;
        let mut queues = self.queues.lock().expect("project queue lock");
        if self.stopping.load(Ordering::Acquire) {
            return Err(stopped());
        }
        queues
            .entry(project_id)
            .or_insert_with(|| {
                Some(QueueRunner::new_with_close(
                    self.database.clone(),
                    self.executor.clone(),
                    project_id,
                    false,
                    self.usage.clone(),
                    Some(self.playback.lease()),
                    true,
                    self.stopping.clone(),
                ))
            })
            .clone()
            .ok_or_else(stopped)
    }

    pub async fn remove_project(&self, project_id: Uuid) -> Result<(), QueueError> {
        store::require_project(&self.database, project_id)?;
        let queue = self
            .queues
            .lock()
            .expect("project queue lock")
            .entry(project_id)
            .or_insert(None)
            .clone();
        if let Some(queue) = queue {
            let queues = self.queues.clone();
            // Keep the ownership boundary registered until cleanup succeeds. A
            // disconnected caller must not abandon cleanup or its final removal.
            tokio::spawn(async move {
                queue.shutdown().await?;
                let mut queues = queues.lock().expect("project queue lock");
                if queues
                    .get(&project_id)
                    .and_then(Option::as_ref)
                    .is_some_and(|current| current.requests.same_channel(&queue.requests))
                {
                    queues.insert(project_id, None);
                }
                Ok::<(), QueueError>(())
            })
            .await
            .map_err(|error| {
                QueueError::Unavailable(format!(
                    "Project cleanup stopped unexpectedly; ownership retained: {error}"
                ))
            })??;
        }
        Ok(())
    }

    /// Reopen only an ownership boundary that completed shutdown successfully.
    /// Actor failures and incomplete cleanup are never replaced or retried here.
    pub fn reconcile_project(&self, project_id: Uuid) -> Result<(), QueueError> {
        crate::project_binding::require_ready(&self.database, project_id)?;
        let mut queues = self.queues.lock().expect("project queue lock");
        if self.stopping.load(Ordering::Acquire) {
            return Err(stopped());
        }
        match queues.get_mut(&project_id) {
            Some(slot @ None) => {
                *slot = Some(QueueRunner::new_with_close(
                    self.database.clone(),
                    self.executor.clone(),
                    project_id,
                    false,
                    self.usage.clone(),
                    Some(self.playback.lease()),
                    false,
                    self.stopping.clone(),
                ));
            }
            Some(Some(queue)) if queue.requests.is_closed() => {
                return Err(queue.unavailable());
            }
            _ => {}
        }
        Ok(())
    }

    pub fn begin_shutdown(&self) {
        let _queues = self.queues.lock().expect("project queue lock");
        if !self.stopping.swap(true, Ordering::AcqRel) {
            self.executor.stop_provisioning();
        }
    }

    pub async fn shutdown(&self) -> Result<(), QueueError> {
        self.begin_shutdown();
        let mut complete = self.shutdown_complete.lock().await;
        if *complete {
            return Ok(());
        }
        let queues = self
            .queues
            .lock()
            .expect("project queue lock")
            .values()
            .filter_map(Option::as_ref)
            .cloned()
            .collect::<Vec<_>>();
        let mut failure = None;
        for result in futures_util::future::join_all(queues.iter().map(QueueRunner::shutdown)).await {
            if let Err(error) = result {
                failure.get_or_insert(error);
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        self.executor.close().await.map_err(QueueError::Unavailable)?;
        *complete = true;
        Ok(())
    }
}
fn stopped() -> QueueError {
    QueueError::Unavailable("The execution queue is shutting down.".into())
}
fn is_human_checkpoint(task: &Task) -> bool {
    matches!(
        task.task_config.as_ref(),
        Some(TaskConfig::AgenticLoop {
            loop_pattern: AgenticLoopPattern::HumanCheckpoint,
            ..
        })
    )
}

impl Worker {
    fn active_attempt(&self, id: Uuid) -> Result<Uuid, QueueError> {
        self.active
            .get(&id)
            .and_then(|active| active.task.execution_attempt)
            .ok_or_else(|| store::StoreError::RunningConflict.into())
    }

    fn remove_active(&mut self, id: Uuid) -> Option<Active> {
        self.state.active_task_ids.retain(|active| *active != id);
        self.active.remove(&id)
    }

    fn control_parallelism(&mut self, input: ProjectParallelism) -> Result<Project, QueueError> {
        let project = store::control_parallelism_in(&self.database, self.project_id, input)?;
        if let Err(error) = self.launch() {
            self.record_error(&error);
        }
        self.publish();
        Ok(project)
    }

    fn maintenance_held(&mut self) -> Result<bool, QueueError> {
        self.state.maintenance = maintenance::get(&self.database)?;
        Ok(self.state.maintenance.operation_id.is_some())
    }

    fn require_admission(&self) -> Result<(), QueueError> {
        if self.stopping.load(Ordering::Acquire) {
            return Err(stopped());
        }
        if !self.pending_completions.is_empty() {
            return Err(Self::completion_pending());
        }
        if let Some(owner) = maintenance::get(&self.database)?.operation_id {
            return Err(MaintenanceError::Conflict(format!(
                "Maintenance operation {owner} is holding new admissions."
            ))
            .into());
        }
        Ok(())
    }

    fn maintenance_changed(&mut self) -> Result<(), QueueError> {
        let held = self.maintenance_held()?;
        // Neither a maintenance release nor restored Play intent retries failures.
        self.retry_tasks.clear();
        let result = if held { Ok(()) } else { self.launch() };
        self.publish();
        result
    }

    async fn presence_changed(&mut self) -> Result<(), QueueError> {
        self.state.user_presence = presence::get(&self.database)?;
        if self.state.user_presence.mode == UserMode::Afk {
            let human_ids: Vec<_> = self
                .active
                .values()
                .filter(|active| presence::human_dependent(&active.task))
                .map(|active| active.id)
                .collect();
            for id in human_ids {
                if self.pending_completions.contains_key(&CompletionOwner::Task(id)) {
                    continue;
                }
                if self
                    .active
                    .get(&id)
                    .is_some_and(|active| presence::ordinary_human(&active.task))
                {
                    self.delete_afk_active(id).await?;
                } else {
                    if self
                        .active
                        .get(&id)
                        .is_some_and(|active| active.handle.is_none())
                    {
                        return Err(QueueError::Unavailable(
                            "Owned task cleanup is incomplete; reconcile ownership before deferring it.".into(),
                        ));
                    }
                    let playing = self.state.playing;
                    let expected_attempt = self.active_attempt(id)?;
                    self.cleanup_active(id).await?;
                    let subtasks = self.executor.subtask_snapshot(id);
                    presence::defer_owned(
                        &self.database,
                        self.project_id,
                        id,
                        expected_attempt,
                        subtasks.as_deref(),
                    )?;
                    self.executor.clear_task(id, Some(expected_attempt));
                    self.remove_active(id);
                    self.state.playing = playing;
                }
            }
            self.defer_workflow_human_wait()?;
        } else if self.workflow_active.is_none() {
            self.workflow_active = self.deferred_workflow_wait.take();
            if let Some(id) = self.workflow_run {
                self.launch_workflow(id, false)?;
            }
        }
        self.launch()?;
        self.publish();
        Ok(())
    }

    async fn delete_afk_active(&mut self, id: Uuid) -> Result<AfkTaskDeletion, QueueError> {
        if self.active.get(&id).is_some_and(|active| {
            active.kind != ActiveKind::PromptUserToCompleteTask && active.handle.is_none()
        }) {
            return Err(QueueError::Unavailable(
                "Owned task cleanup is incomplete; reconcile ownership before deletion.".into(),
            ));
        }
        let playing = self.state.playing;
        let expected_attempt = self.active_attempt(id)?;
        store::require_not_prerequisite_in(&self.database, self.project_id, id)?;
        self.cleanup_active(id).await?;
        let deleted =
            store::delete_afk_owned_in(&self.database, self.project_id, id, expected_attempt)?;
        self.executor.clear_task(id, Some(expected_attempt));
        self.remove_active(id);
        self.state.playing = playing;
        Ok(deleted)
    }

    fn defer_workflow_human_wait(&mut self) -> Result<(), QueueError> {
        if self.routing_active.is_some() || self.deferred_workflow_wait.is_some() {
            return Ok(());
        }
        let Some(active) = self
            .workflow_active
            .as_ref()
            .filter(|a| a.handle.is_none() && a.task.is_none() && !a.cleanup_incomplete)
        else {
            return Ok(());
        };
        let run = workflow::get_run_in(&self.database, self.project_id, active.run_id)?;
        let human = run
            .attempts
            .iter()
            .find(|a| a.id == active.attempt_id)
            .is_some_and(|attempt| {
                attempt.status == "waiting"
                    && run.definition.nodes.iter().any(|node| {
                        node.id == attempt.node_id && node.human_checkpoint()
                    })
            });
        if human {
            self.deferred_workflow_wait = self.workflow_active.take();
            if let Some(id) = self.workflow_run {
                self.launch_workflow(id, false)?;
            }
        }
        Ok(())
    }

    fn workflow_usage_task(&self) -> Option<Uuid> {
        let active = self.workflow_active.as_ref()?;
        active.task.as_ref().map(|task| task.id).or_else(|| {
            self.routing_active
                .as_ref()
                .filter(|active| !active.generation)
                .map(|active| active.id)
        })
    }

    fn sync_workflow_usage(&mut self) -> Result<(), QueueError> {
        let Some(task) = self.workflow_usage_task() else {
            return Ok(());
        };
        let active = self.workflow_active.as_ref().unwrap();
        let wait = self.executor.usage_wait(task);
        let mut run = workflow::get_run_in(&self.database, self.project_id, active.run_id)?;
        let completed = wait.completed.saturating_sub(self.workflow_usage_completed);
        if completed.is_zero() && wait.started.is_some() == run.usage_wait_started_at_ms.is_some() {
            return Ok(());
        }
        run.usage_wait_ms = run
            .usage_wait_ms
            .saturating_add(completed.as_millis().min(u64::MAX as u128) as u64);
        run.usage_wait_started_at_ms = wait.started.map(|since| {
            workflow::now_ms()
                .saturating_sub(since.elapsed().as_millis().min(u64::MAX as u128) as u64)
        });
        workflow::save_run_in(&self.database, self.project_id, &run)?;
        self.workflow_usage_completed = wait.completed;
        Ok(())
    }

    fn usage_changed(&mut self) -> Result<(), QueueError> {
        self.publish();
        self.sync_workflow_usage()?;
        if let Some(id) = self.workflow_run {
            if self.workflow_active.is_none() {
                self.launch_workflow(id, self.workflow_step_pending)?;
            } else if self.routing_active.is_none() && !self.usage.snapshot().paused {
                let run = workflow::get_run_in(&self.database, self.project_id, id)?;
                if !run.paused || self.workflow_step_pending {
                    if let Some(decision) = routing::decisions_in(&self.database, self.project_id)?
                        .into_iter()
                        .find(|decision| {
                            decision.run_id == Some(id) && decision.status == "evaluating"
                        })
                    {
                        self.launch_decision(decision)?;
                    }
                }
            }
        }
        self.launch()
    }

    fn require_usage_available(&self) -> Result<(), QueueError> {
        if self.usage.snapshot().paused {
            return Err(WorkflowError::Conflict(
                "Provider usage guard is holding new work. Playback resumes automatically when quota is available; manual starts must wait for release.".into(),
            ).into());
        }
        Ok(())
    }

    fn start_generation(&mut self, config: Configuration) -> Result<Generation, QueueError> {
        self.require_admission()?;
        crate::project_binding::require_ready(&self.database, self.project_id)?;
        self.require_usage_available()?;
        if self.state.playing
            || !self.active.is_empty()
            || self.workflow_active.is_some()
            || self.workflow_run.is_some()
            || self.routing_active.is_some()
            || self.list_active.is_some()
            || routing::pending_plain_in(&self.database, self.project_id)?.is_some()
        {
            return Err(WorkflowError::Conflict("Pause playback and finish its owned task/workflow/decision before generating connection code.".into()).into());
        }
        workflow::require_reconciled_in(&self.database, self.project_id)?;
        let generation = routing::create_generation_in(&self.database, self.project_id, config)?;
        self.executor.set_dispatch_paused(self.project_id, false);
        let (cancellation, receiver) = watch::channel(false);
        let handle = tokio::spawn(routing::generate(
            self.executor.clone(),
            self.database.clone(),
            self.project_id,
            generation.clone(),
            Cancellation(receiver),
        ));
        self.routing_active = Some(ActiveRouting {
            id: generation.id,
            generation: true,
            cancellation,
            handle: Some(handle),
            cancelled: false,
            cleanup_incomplete: false,
        });
        Ok(generation)
    }
    fn cancel_generation(&mut self, id: Uuid) -> Result<Generation, QueueError> {
        if self.pending_completions.contains_key(&CompletionOwner::Routing(id)) {
            return Err(Self::completion_pending());
        }
        let mut generation = routing::generation_in(&self.database, self.project_id, id)?;
        if generation.status != "running" {
            return Ok(generation);
        }
        let active = self
            .routing_active
            .as_mut()
            .filter(|a| a.generation && a.id == id)
            .ok_or_else(|| {
                WorkflowError::Conflict(
                    "Generation is not owned by this backend; reconcile after restart.".into(),
                )
            })?;
        active.cancelled = true;
        active.cancellation.send_replace(true);
        generation.status = "cancelled".into();
        generation.error = Some(
            "Cancellation requested; process ownership retained until cleanup completes.".into(),
        );
        routing::save_generation_in(&self.database, self.project_id, &generation)?;
        Ok(generation)
    }
    fn launch_decision(&mut self, d: ConnectionDecision) -> Result<(), QueueError> {
        if self.stopping.load(Ordering::Acquire) {
            return Ok(());
        }
        // A successful source may finish before earlier independent owners.
        // Preserve its durable decision, but never evaluate/traverse until drain.
        if !self.active.is_empty() || self.list_active.is_some() {
            return Ok(());
        }
        if d.status == "evaluating" {
            crate::project_binding::require_ready(&self.database, self.project_id)?;
        }
        if presence::get(&self.database)?.mode == UserMode::Afk
            && routing::human_wait_in(&self.database, self.project_id, &d)?
        {
            self.defer_workflow_human_wait()?;
            return Ok(());
        }
        if self.usage.snapshot().paused && d.status == "evaluating" {
            if let Some(id) = d.run_id {
                let mut run = workflow::get_run_in(&self.database, self.project_id, id)?;
                if !run.expired() && (!run.paused || self.workflow_step_pending) {
                    run.begin_usage_wait();
                    workflow::save_run_in(&self.database, self.project_id, &run)?;
                }
            }
            return Ok(());
        }
        if self.routing_active.is_some() {
            return Ok(());
        }
        if d.status != "evaluating" {
            if d.run_id.is_none() {
                if d.status != "waiting" || d.error.is_some() {
                    self.state.playing = false;
                }
                self.state.error = d.error;
                self.publish();
            }
            return Ok(());
        }
        if let Some(id) = d.run_id {
            let mut run = workflow::get_run_in(&self.database, self.project_id, id)?;
            run.finish_usage_wait();
            workflow::save_run_in(&self.database, self.project_id, &run)?;
        }
        let c = routing::revision_in(&self.database, self.project_id, d.connection_id, d.revision)?;
        let (cancellation, receiver) = watch::channel(false);
        let id = d.id;
        let handle = tokio::spawn(routing::evaluate_in(
            self.executor.clone(),
            self.project_id,
            crate::project_binding::require_ready(&self.database, self.project_id)?
                .workspace_binding
                .cwd
                .expect("ready project cwd"),
            c,
            d,
            Cancellation(receiver),
        ));
        self.routing_active = Some(ActiveRouting {
            id,
            generation: false,
            cancellation,
            handle: Some(handle),
            cancelled: false,
            cleanup_incomplete: false,
        });
        Ok(())
    }
    fn finish_routing(&mut self, result: ExecutionResult) -> Result<(), QueueError> {
        self.finish_routing_result(&result, None)
    }

    fn finish_routing_result(
        &mut self,
        result: &ExecutionResult,
        receipt: Option<(u64, bool)>,
    ) -> Result<(), QueueError> {
        if let Some(active) = self.routing_active.as_mut() {
            active.handle = None;
        }
        self.sync_workflow_usage()?;
        let Some(active) = self.routing_active.as_mut() else {
            return Ok(());
        };
        let (id, generation, cancelled) = (active.id, active.generation, active.cancelled);
        if !result.cleanup_complete {
            active.cleanup_incomplete = true;
            let error = result.error.clone().unwrap_or_else(|| {
                "Connection process cleanup incomplete; ownership retained".into()
            });
            if generation {
                let mut g = routing::generation_in(&self.database, self.project_id, id)?;
                g.status = "failed".into();
                g.error = Some(error.clone());
                routing::save_generation_in(&self.database, self.project_id, &g)?;
            } else if routing::decision_in(&self.database, self.project_id, id)?.status
                != "cancelled"
            {
                routing::fail_decision_in(&self.database, self.project_id, id, "failed", &error)?;
            }
            return Err(QueueError::Unavailable(error));
        }
        if generation {
            let mut g = routing::generation_in(&self.database, self.project_id, id)?;
            if cancelled {
                g.status = "cancelled".into();
                g.error = Some("Generation cancelled; nothing activated".into());
            } else if result.success {
                g.status = "succeeded".into();
                g.code_sha256 = Some(routing::code_digest(&result.output));
                g.code = Some(result.output.clone());
                g.error = None;
            } else {
                g.status = "failed".into();
                g.error = result.error.clone();
            }
            routing::save_generation_in(&self.database, self.project_id, &g)?;
            self.executor.clear_task(id, None);
            self.routing_active = None;
            return Ok(());
        }
        let decision = routing::complete_owned_evaluation_in(
            &self.database,
            self.project_id,
            id,
            result,
            cancelled,
            receipt,
        )?;
        self.executor.clear_task(id, None);
        self.routing_active = None;
        if decision.status == "cancelled" {
            self.release_cancelled_decision(&decision);
        }
        if decision.status == "resolved" {
            self.after_decision(&decision)?;
        } else if decision.run_id.is_none() {
            if decision.status != "waiting" || decision.error.is_some() {
                self.state.playing = false;
            }
            self.state.error = decision.error;
            self.publish();
        }
        if !receipt.is_some_and(|(_, recovering)| recovering)
            && presence::get(&self.database)?.mode == UserMode::Afk
        {
            self.defer_workflow_human_wait()?;
            self.launch()?;
        }
        Ok(())
    }
    fn after_decision(&mut self, d: &ConnectionDecision) -> Result<(), QueueError> {
        if let Some(run_id) = d.run_id {
            let run = workflow::get_run_in(&self.database, self.project_id, run_id)?;
            if d.status == "evaluating" {
                // A composite answer commits one condition, not the gate.
                // Keep the pinned workflow attempt while automation evaluates.
                if !run.paused || self.workflow_step_pending {
                    self.launch_decision(d.clone())?;
                }
                return Ok(());
            }
            if self.deferred_workflow_wait.as_ref().is_some_and(|a| {
                a.run_id == run_id
                    && run.attempts.iter().any(|attempt| {
                        attempt.id == a.attempt_id && attempt.finished_at_ms.is_some()
                    })
            }) {
                self.deferred_workflow_wait = None;
            }
            if self
                .workflow_active
                .as_ref()
                .is_some_and(|a| a.run_id == run_id && a.handle.is_none() && a.task.is_none())
            {
                self.workflow_active = None;
            }
            if run.paused || run.terminal() {
                self.workflow_run = None;
            } else {
                self.launch_workflow(run_id, false)?;
            }
        } else {
            self.launch()?;
            self.publish();
        }
        Ok(())
    }
    fn release_cancelled_decision(&mut self, d: &ConnectionDecision) {
        if self.routing_active.is_some() {
            return;
        }
        if let Some(id) = d.run_id {
            if self
                .workflow_active
                .as_ref()
                .is_some_and(|a| a.run_id == id && a.handle.is_none() && a.task.is_none())
            {
                self.workflow_active = None;
                self.workflow_run = None;
            }
        }
    }
    fn control_decision(
        &mut self,
        id: Uuid,
        control: DecisionControl,
    ) -> Result<ConnectionDecision, QueueError> {
        if self.pending_completions.contains_key(&CompletionOwner::Routing(id)) {
            return Err(Self::completion_pending());
        }
        routing::decision_in(&self.database, self.project_id, id)?;
        match control.action.as_str() {
            "retry" => {
                self.require_admission()?;
                self.require_usage_available()?;
                if self.routing_active.is_some()
                    || !self.active.is_empty()
                    || self.list_active.is_some()
                {
                    return Err(WorkflowError::Conflict(
                        "Execution cleanup/operation still owns the queue".into(),
                    )
                    .into());
                }
                let d = routing::retry_in(
                    &self.database,
                    self.project_id,
                    id,
                    control.evidence.as_deref(),
                )?;
                self.executor.set_dispatch_paused(self.project_id, false);
                self.launch_decision(d.clone())?;
                Ok(d)
            }
            "cancel" => {
                if control.evidence.is_some() {
                    return Err(WorkflowError::Validation(
                        "evidence is only valid for retry".into(),
                    )
                    .into());
                }
                if let Some(active) = self
                    .routing_active
                    .as_mut()
                    .filter(|a| !a.generation && a.id == id)
                {
                    active.cancelled = true;
                    active.cancellation.send_replace(true);
                }
                self.state.playing = false;
                self.publish();
                let d = routing::fail_decision_in(
                    &self.database,
                    self.project_id,
                    id,
                    "cancelled",
                    "Decision cancelled; no choice or traversal; the ordinary queue remains paused until deliberate Play",
                )?;
                questions::refresh(&self.database)?;
                self.release_cancelled_decision(&d);
                Ok(d)
            }
            _ => Err(
                WorkflowError::Validation("decision action must be retry or cancel".into()).into(),
            ),
        }
    }
    fn sync_playback_inhibition(&mut self) -> Result<(), QueueError> {
        if self.playback.is_none() {
            return Ok(());
        }
        let workflow_playing = match self.workflow_run {
            Some(id) => {
                let run = workflow::get_run_in(&self.database, self.project_id, id)?;
                !run.terminal() && (!run.paused || self.workflow_step_pending)
            }
            None => false,
        };
        let orchestration_playing = !self.executor.dispatch_paused(self.project_id)
            && (self
                .list_active
                .as_ref()
                .is_some_and(|active| active.handle.is_some())
                || self
                    .routing_active
                    .as_ref()
                    .is_some_and(|active| !active.cancelled && active.handle.is_some()));
        if let Some(playback) = &mut self.playback {
            playback.set_playing(self.state.playing || workflow_playing || orchestration_playing);
        }
        Ok(())
    }

    fn state_snapshot(&self) -> QueueState {
        let mut state = self.state.clone();
        let pending = self.pending_completions.iter().min_by_key(|(owner, receipt)| {
            (receipt.retry_at.is_some(), receipt.received_at_ms, **owner)
        });
        if let Some((_, receipt)) = pending {
            state.error = receipt.persistence_error.as_ref().map(|error| {
                format!("Execution completion not durable; playback paused ({} pending): {error}",
                    self.pending_completions.len())
            });
        } else if state.error.is_none() && !state.playing {
            state.error = self.reconciled_completion_error.as_ref().map(|error| {
                format!("Execution completion committed after a persistence error; playback remains paused: {error}")
            });
        }
        state
    }

    fn publish(&mut self) {
        self.state.usage = self.usage.snapshot();
        self.published.send_replace(self.state_snapshot());
    }

    fn control_managed_agent(
        &mut self,
        id: Uuid,
        input: ControlManagedAgent,
    ) -> Result<ManagedAgent, QueueError> {
        let agent = store::control_managed_agent_in(&self.database, self.project_id, id, input)?;
        self.executor
            .set_agent_paused(self.project_id, id, agent.paused);
        // Persistence and the live gate succeed together; launch failures remain queue
        // diagnostics, not a misleading failure of the already-durable control.
        if !agent.paused && self.state.playing {
            if let Err(error) = self.launch() {
                self.record_error(&error);
            }
        }
        self.publish();
        Ok(agent)
    }

    async fn reconcile_native_exits(&mut self) -> Result<(), QueueError> {
        let observed = self.executor.observe_native_exits(self.project_id).await;
        let mut errors: Vec<_> = observed.err().into_iter().collect();
        // The receipt survives a turn failure, cleanup, or backend restart.
        // The actor (not the observer) owns cancellation, history and admission.
        for (slot, runtime) in store::pending_native_exits(&self.database, self.project_id)? {
            if let Err(error) = self.delete_owned_runtime(slot, runtime).await {
                errors.push(error.to_string());
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(QueueError::Unavailable(errors.join(" ")))
        }
    }

    async fn reconcile_task_agents(&mut self) -> Result<(), QueueError> {
        let mut slots = HashSet::new();
        let mut owners = HashSet::new();
        let mut errors = Vec::new();
        for agent in store::list_managed_agents_in(&self.database, self.project_id)?.agents {
            owners.insert(agent.id);
            slots.insert(format!("agent:{}", agent.id));
        }
        for task in store::list_in(&self.database, self.project_id)? {
            if task.status == Status::Done
                || !task.owns_agent()
                || task.agent_id.is_some_and(|id| !owners.contains(&id))
                || task.agent_id.is_none()
                    && task.execution_state == crate::types::ExecutionState::Failed
                || store::native_runtime_task_deleted_in(&self.database, self.project_id, task.id)?
                || !slots.insert(task.agent_slot())
            {
                continue;
            }
            // Reuse verified ownership without claiming a task or sending its prompt.
            // Do not roll back other persisted owners if one slot is unavailable.
            if let Err(error) = self.executor.provision(task).await {
                errors.push(error);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(QueueError::Unavailable(errors.join(" ")))
        }
    }

    async fn reconcile_managed_agents(&mut self) -> Result<(), QueueError> {
        if maintenance::get(&self.database)?.operation_id.is_some() {
            return Ok(());
        }
        let mut errors: Vec<_> = self.reconcile_native_exits().await.err()
            .map(|error| error.to_string()).into_iter().collect();
        if crate::project_binding::require_ready(&self.database, self.project_id).is_err() {
            return if errors.is_empty() { Ok(()) } else { Err(QueueError::Unavailable(errors.join(" "))) };
        }
        for agent in store::list_managed_agents_in(&self.database, self.project_id)?.agents {
            self.executor
                .set_agent_paused(self.project_id, agent.id, agent.paused);
            let owner = agent.id;
            match self.executor.reconcile_managed_agent(agent).await {
                Ok(Some(revision)) => {
                    if store::pause_unenrolled_owner(&self.database, self.project_id, owner, revision)?
                        && let Err(error) = self.retire_paused_managed_agent(owner).await
                    {
                        errors.push(error.to_string());
                    }
                }
                Ok(None) => {}
                Err(error) => errors.push(error),
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(QueueError::Unavailable(errors.join(" ")))
        }
    }

    async fn play(&mut self, playing: bool) -> Result<(), QueueError> {
        if self.stopping.load(Ordering::Acquire) {
            return Err(stopped());
        }
        if playing && !self.pending_completions.is_empty() {
            return Err(Self::completion_pending());
        }
        if self.maintenance_held()? {
            self.state.playing = playing;
            if playing {
                self.reconciled_completion_error = None;
            }
            self.retry_tasks.clear();
            return Ok(());
        }
        if playing {
            crate::project_binding::require_ready(&self.database, self.project_id)?;
            // A valid running bridge can outlive its runtime row. Restore that
            // exact owner before project-wide recovery evaluates its provenance.
            self.reconcile_managed_agents().await?;
            self.executor
                .verify_project(self.project_id)
                .await
                .map_err(QueueError::Unavailable)?;
            self.reconcile_task_agents().await?;
        }
        self.state.playing = playing;
        if !playing {
            self.retry_tasks.clear();
            return Ok(());
        }
        self.state.error = None;
        self.reconciled_completion_error = None;
        workflow::require_reconciled_in(&self.database, self.project_id)?;
        if self
            .list_active
            .as_ref()
            .is_some_and(|active| active.handle.is_some())
            && self.executor.dispatch_paused(self.project_id)
        {
            // Resume the requested orchestration, not unrelated plain work.
            self.state.playing = false;
            self.executor.set_dispatch_paused(self.project_id, false);
            return Ok(());
        }
        if self
            .routing_active
            .as_ref()
            .is_some_and(|active| active.handle.is_some())
            && self.workflow_run.is_none()
            && self.executor.dispatch_paused(self.project_id)
        {
            self.executor.set_dispatch_paused(self.project_id, false);
            return Ok(());
        }
        if self.routing_active.is_some() || self.list_active.is_some() {
            return Err(WorkflowError::Conflict(
                "Connection evaluation/generation owns the execution slot.".into(),
            )
            .into());
        }
        let pending = routing::pending_plain_in(&self.database, self.project_id)?;
        if pending.as_ref().is_some_and(|decision| {
            decision.status != "evaluating"
                && (decision.status != "waiting" || decision.error.is_some())
        }) {
            return Err(WorkflowError::Conflict(
                "Resolve or reconcile the outstanding connection decision before Play.".into(),
            )
            .into());
        }
        if self.workflow_run.is_some() || self.workflow_active.is_some() {
            return Err(WorkflowError::Conflict(
                "A workflow is executing or waiting; pause/complete/cancel it before plain Play."
                    .into(),
            )
            .into());
        }
        for active in self.active.values() {
            if active.kind != ActiveKind::PromptUserToCompleteTask && active.handle.is_none() {
                return Err(QueueError::Unavailable(
                    "Owned task cleanup is incomplete; playback remains paused.".into(),
                ));
            }
            if matches!(
                active.kind,
                ActiveKind::PromptUserToCompleteTask | ActiveKind::AskUser
            ) {
                if presence::get(&self.database)?.mode == UserMode::Afk {
                    return self.presence_changed().await;
                }
                // Playback intent is retained until completion or an AFK deletion boundary.
                return Ok(());
            }
        }
        if pending
            .as_ref()
            .is_some_and(|decision| decision.status == "waiting")
        {
            // A pending human choice is neither a failure nor permission to bypass its gate.
            return Ok(());
        }
        // Play authorizes only the failures already observed at this boundary.
        // Retain all of them across capacity/quota waits, never future failures.
        self.retry_tasks = store::list_in(&self.database, self.project_id)?
            .into_iter()
            .filter(|task| {
                task.native_source.is_none()
                    && task.trigger_mode.fifo_entry()
                    && task.execution_state == ExecutionState::Failed
            })
            .map(|task| task.id)
            .collect();
        if self.usage.snapshot().paused {
            return Ok(());
        }
        self.executor
            .ready()
            .await
            .map_err(QueueError::Unavailable)?;
        self.launch()
    }

    fn launch(&mut self) -> Result<(), QueueError> {
        if self.stopping.load(Ordering::Acquire) || !self.pending_completions.is_empty() {
            return Ok(());
        }
        let held = self.maintenance_held()?;
        self.state.user_presence = presence::get(&self.database)?;
        if !self.state.playing
            || self.workflow_run.is_some()
            || self.workflow_active.is_some()
            || self.routing_active.is_some()
            || self.list_active.is_some()
            || self.usage.snapshot().paused
        {
            return Ok(());
        }
        crate::project_binding::require_ready(&self.database, self.project_id)?;
        if let Some(decision) = routing::pending_plain_in(&self.database, self.project_id)? {
            self.launch_decision(decision)?;
            return Ok(());
        }
        if held {
            return Ok(());
        }
        if !self.retry_tasks.is_empty() {
            let tasks = store::list_in(&self.database, self.project_id)?;
            self.retry_tasks.retain(|id| {
                tasks
                    .iter()
                    .any(|task| task.id == *id && task.execution_state == ExecutionState::Failed)
            });
        }
        // The transaction is the capacity/owner/barrier authority. Claim exactly
        // one new attempt at a time, preserving every previously spawned handle.
        while !self.stopping.load(Ordering::Acquire) {
            let Some(task) = store::claim_queue_task_in(
                &self.database,
                self.project_id,
                &self.retry_tasks,
            )? else {
                break;
            };
            self.retry_tasks.remove(&task.id);
            self.launch_claimed(task)?;
        }
        Ok(())
    }

    fn launch_claimed(&mut self, task: Task) -> Result<(), QueueError> {
        if task.execution_attempt.is_none() || self.active.contains_key(&task.id) {
            return Err(store::StoreError::RunningConflict.into());
        }
        let (cancellation, receiver) = watch::channel(false);
        let (kind, handle) = match task.task_kind {
            TaskKind::PromptUserToCompleteTask => (ActiveKind::PromptUserToCompleteTask, None),
            TaskKind::AskUser => {
                let future = self
                    .executor
                    .execute_dialog(task.clone(), Cancellation(receiver));
                (ActiveKind::AskUser, Some(tokio::spawn(future)))
            }
            _ => {
                let future = self.executor.execute(task.clone(), Cancellation(receiver));
                (ActiveKind::Automated, Some(tokio::spawn(future)))
            }
        };
        self.state.active_task_ids.push(task.id);
        self.active.insert(
            task.id,
            Active {
                id: task.id,
                task,
                kind,
                cancellation,
                handle,
            },
        );
        self.publish();
        Ok(())
    }

    async fn finish_worker(&mut self, id: Uuid, result: &ExecutionResult) -> Result<(), QueueError> {
        let active = self.active.get(&id).expect("admitted active worker");
        if !result.success {
            let slot = active.task.agent_slot();
            let owner = active.task.agent_id.map(|id| format!("agent:{id}"));
            if let Some((slot, runtime)) = store::pending_native_exits(&self.database, self.project_id)?
                .into_iter().find(|(pending, _)| *pending == slot || owner.as_ref() == Some(pending))
            {
                // The worker itself may have witnessed /exit before the roster
                // poll. Drain it as an owner deletion, not a project-wide Pause.
                // Native deletion may have partially completed. Never replay it.
                return self.delete_owned_runtime(slot, runtime).await.map_err(|error| {
                    QueueError::Unavailable(format!("Native owner deletion did not complete: {error}"))
                });
            }
        }
        self.finish(id, result)
    }

    fn finish(&mut self, id: Uuid, result: &ExecutionResult) -> Result<(), QueueError> {
        self.state.user_presence = presence::get(&self.database)?;
        if !result.success || result.retry {
            self.retry_tasks.clear();
        }
        let continue_failure = !result.success
            && !result.retry
            && result.cleanup_complete
            && result.failure_kind == FailureKind::Task
            && self.state.user_presence.mode == UserMode::Afk;
        let Some(active) = self.active.get_mut(&id) else {
            return Ok(());
        };
        active.handle = None;
        if !result.cleanup_complete {
            self.state.playing = false;
            self.state.error = result.error.clone();
            self.publish();
            return Err(QueueError::Unavailable(
                "Task process cleanup is incomplete; the running claim is retained.".into(),
            ));
        }
        let expected_attempt = active
            .task
            .execution_attempt
            .ok_or(store::StoreError::RunningConflict)?;
        if presence::ordinary_human(&active.task)
            && self.state.user_presence.mode == UserMode::Afk
            && (result.success || result.failure_kind == FailureKind::Task)
        {
            store::require_not_prerequisite_in(&self.database, self.project_id, active.id)?;
            store::delete_afk_owned_in(
                &self.database,
                self.project_id,
                active.id,
                expected_attempt,
            )?;
            self.executor.clear_task(active.id, Some(expected_attempt));
            self.remove_active(id);
            let launched = self.launch();
            self.publish();
            return launched;
        }
        if result.failure_kind == FailureKind::HumanDeferred {
            presence::defer_owned(
                &self.database,
                self.project_id,
                active.id,
                expected_attempt,
                Some(&result.subtasks),
            )?;
            self.executor.clear_task(active.id, Some(expected_attempt));
            self.remove_active(id);
            let launched = self.launch();
            self.publish();
            return launched;
        }
        if result.retry {
            self.state.playing = false;
            let error = result
                .error
                .as_deref()
                .unwrap_or("Task returned to To do for retry.");
            self.state.error = Some(error.into());
            store::retry_execution_in(
                &self.database,
                self.project_id,
                active.id,
                expected_attempt,
                error,
            )?;
            self.executor.clear_task(active.id, Some(expected_attempt));
            self.remove_active(id);
            self.publish();
            return Ok(());
        }
        if !result.success {
            if !continue_failure {
                self.state.playing = false;
            }
            self.state.error = result
                .error
                .clone()
                .or_else(|| Some("Task execution failed.".into()));
        }
        // Claim, finish, pause and every mutation are serialized by this single owner.
        let finished = store::finish_queue_execution_in(
            &self.database,
            self.project_id,
            active.id,
            expected_attempt,
            result.success,
            &result.output,
            result.error.as_deref(),
            &result.subtasks,
            self.state.playing && !self.stopping.load(Ordering::Acquire) && !self.usage.snapshot().paused,
            continue_failure,
        )?;
        if finished.is_none() {
            // Cleanup is confirmed, but this admission no longer owns the row.
            // Do not clear task-keyed executor state belonging to a newer claim.
            self.remove_active(id);
            let error = QueueError::from(store::StoreError::RunningConflict);
            self.record_error(&error);
            return Err(error);
        }
        self.executor.clear_task(active.id, Some(expected_attempt));
        self.remove_active(id);
        let launched = self.launch();
        self.publish();
        launched
    }

    fn completion_pending() -> QueueError {
        QueueError::Unavailable(
            "Execution has returned a result whose completion is not yet durable; admission remains paused.".into(),
        )
    }

    fn workflow_completion_pending(&self) -> bool {
        self.pending_completions
            .keys()
            .any(|owner| !matches!(owner, CompletionOwner::Task(_)))
    }

    async fn persist_completion(
        &mut self,
        owner: CompletionOwner,
        mut receipt: PendingCompletion,
        recovering: bool,
    ) {
        let result = &receipt.result;
        let timing = Some((receipt.received_at_ms, recovering));
        let outcome = match owner {
            CompletionOwner::Task(id) => self.finish_worker(id, result).await,
            CompletionOwner::Workflow(_) => self.finish_workflow_result(result, timing),
            CompletionOwner::Routing(_) => self.finish_routing_result(result, timing),
        };
        if let Err(error) = outcome {
            let still_owned = match owner {
                CompletionOwner::Task(id) => self.active.contains_key(&id),
                CompletionOwner::Workflow(id) => self.workflow_active.as_ref().is_some_and(|a| a.attempt_id == id),
                CompletionOwner::Routing(id) => self.routing_active.as_ref().is_some_and(|a| a.id == id),
            };
            let sql = match &error {
                QueueError::Store(store::StoreError::Sql(sql))
                | QueueError::Store(store::StoreError::Routing(WorkflowError::Sql(sql)))
                | QueueError::Workflow(WorkflowError::Sql(sql)) => Some(sql),
                _ => None,
            };
            // SQLITE_BUSY leaves the write uncommitted even at COMMIT; dropping
            // the transaction rolls it back. Never replay other errors.
            let busy = sql.and_then(rusqlite::Error::sqlite_error_code)
                == Some(rusqlite::ErrorCode::DatabaseBusy);
            if still_owned && (result.cleanup_complete || busy) {
                receipt.retry_at = busy.then(|| tokio::time::Instant::now() + Duration::from_millis(250));
                receipt.persistence_error = Some(error.to_string());
                self.pending_completions.insert(owner, receipt);
                self.pause_after_error();
                self.publish();
            } else {
                self.record_error(&error);
            }
        } else if let Some(error) = receipt.persistence_error.take() {
            self.reconciled_completion_error = Some(error);
            self.publish();
        }
    }

    async fn accept_completion(&mut self, owner: CompletionOwner, result: ExecutionResult) {
        self.persist_completion(
            owner,
            PendingCompletion {
                result, received_at_ms: workflow::now_ms(), retry_at: None, persistence_error: None,
            },
            false,
        ).await;
    }

    fn pause_after_error(&mut self) {
        self.state.playing = false;
        self.retry_tasks.clear();
        // A failed owner stops new admission, not the remaining owners' turns.
        if self.workflow_run.is_none() && self.active.is_empty() {
            self.executor.set_dispatch_paused(self.project_id, true);
        }
    }

    fn record_error(&mut self, error: &QueueError) {
        self.pause_after_error();
        self.state.error = Some(match error {
            QueueError::Store(_) => {
                "Could not persist the execution queue; playback is paused.".into()
            }
            _ => error.to_string(),
        });
        self.publish();
    }

    async fn cleanup_active(&mut self, id: Uuid) -> Result<(), QueueError> {
        if !self.active.values().any(|active| active.id == id) {
            return Ok(());
        }
        self.state.playing = false;
        self.publish();
        let active = self.active.get_mut(&id).expect("active identity checked");
        if self.pending_completions.contains_key(&CompletionOwner::Task(id)) {
            return Err(Self::completion_pending());
        }
        let kind = active.kind;
        active.cancellation.send_replace(true);
        let task = active.task.clone();
        if let Some(handle) = active.handle.take() {
            // Observe completion, but never treat completion racing cancellation as cleanup.
            let _ = handle.await;
        }
        let cleanup = match kind {
            ActiveKind::Automated => self.executor.cancel(task).await,
            ActiveKind::AskUser => self.executor.cancel_dialog(task).await,
            ActiveKind::PromptUserToCompleteTask => Ok(()),
        };
        if let Err(error) = cleanup {
            return self.finish(id, &ExecutionResult::cleanup_failure(error));
        }
        Ok(())
    }

    async fn cancel(&mut self, id: Uuid) -> Result<(), QueueError> {
        if !self.active.values().any(|active| active.id == id) {
            return Ok(());
        }
        self.cleanup_active(id).await?;
        let subtasks = self.executor.subtask_snapshot(id).unwrap_or_default();
        self.finish(
            id,
            &ExecutionResult::failure(
                "Execution cancelled; inspect interrupted work before retrying.",
            )
            .with_subtasks(subtasks),
        )
    }

    async fn delete_task(&mut self, id: Uuid) -> Result<(), QueueError> {
        let task = store::get_in(&self.database, self.project_id, id)?;
        if task.status != Status::Done {
            store::require_not_prerequisite_in(&self.database, self.project_id, id)?;
        }
        if task.native_source.is_some() {
            // This is a local projection, not an execution claim. Never cancel
            // or release the native root, even while its prompt is Running.
            store::delete_in(&self.database, self.project_id, id)?;
            return Ok(());
        }
        let cancelled_owner = self.active.get(&id).and_then(|active| active.task.agent_id);
        if self.active.values().any(|active| active.id == id)
            && task.owns_agent()
            && store::other_agent_references(&self.database, &task)?
        {
            return Err(store::StoreError::RunningConflict.into());
        }

        for decision in routing::decisions_in(&self.database, self.project_id)?
            .into_iter()
            .filter(|decision| {
                routing::blocking(decision) && routing::decision_references_task(decision, id)
            })
        {
            self.control_decision(
                decision.id,
                DecisionControl {
                    action: "cancel".into(),
                    evidence: None,
                },
            )?;
        }

        // A cancelled receipt can still own a process whose cleanup has not completed.
        // Only drain the matching decision; unrelated routing/generation stays owned.
        if let Some(active) = self.routing_active.as_mut() {
            if !active.generation
                && routing::decision_references_task(
                    &routing::decision_in(&self.database, self.project_id, active.id)?,
                    id,
                )
            {
                active.cancelled = true;
                active.cancellation.send_replace(true);
                if let Some(handle) = active.handle.take() {
                    let result = handle.await.unwrap_or_else(|_| {
                        ExecutionResult::cleanup_failure(
                            "Connection worker stopped during task deletion; ownership retained",
                        )
                    });
                    self.finish_routing(result)?;
                }
                if self.routing_active.is_some() {
                    return Err(QueueError::Unavailable(
                        "Connection process cleanup incomplete; task deletion blocked and ownership retained"
                            .into(),
                    ));
                }
            }
        }

        self.cancel(id).await?;
        self.executor
            .release(task)
            .await
            .map_err(QueueError::Unavailable)?;
        if let Some(owner) = cancelled_owner {
            // Cancelling a running turn must drain its tools/processes, but that
            // cleanup is not deletion of the independently created roster owner.
            let agent = store::get_managed_agent_in(&self.database, self.project_id, owner)?;
            self.executor
                .provision_managed_agent(agent)
                .await
                .map_err(QueueError::Unavailable)?;
        }
        store::delete_in(&self.database, self.project_id, id)?;
        self.retry_tasks.remove(&id);
        self.executor.clear_task(id, None);
        Ok(())
    }

    async fn cleanup_completed(&mut self) -> Result<CleanupCompletedResponse, QueueError> {
        let cleanup = || store::cleanup_completed_in(
            &self.database, self.project_id, self.active.keys().copied(),
            self.routing_active.as_ref().map(|worker| (worker.id, worker.generation)),
        );
        let deleted_ids = match cleanup()? {
            store::CompletedCleanup::Deleted(ids) => ids,
            store::CompletedCleanup::NeedsRelease(releases) => {
                // Synthetic workflow/list tasks are not ordinary persisted board
                // rows. Never drain an active consumer in order to clean its slot.
                let used = |key: &str| {
                    self.active.values().map(|active| &active.task)
                        .chain(self.workflow_active.iter().chain(&self.deferred_workflow_wait)
                            .filter_map(|active| active.task.as_ref()))
                        .any(|task| task.owns_agent() && task.agent_slot() == key)
                        || serde_json::from_str::<(Option<String>, Option<Uuid>)>(key)
                            .is_ok_and(|(model, operation)| match operation {
                                Some(id) => self.routing_active.as_ref().is_some_and(|active| active.id == id),
                                None => self.list_active.as_ref().is_some_and(|active| model.as_deref() == Some(active.model.as_str())),
                            })
                };
                if releases.iter().any(|(slot, _)| used(slot)) {
                    return Err(store::StoreError::Conflict("Done cleanup would release a slot used by active work; finish it first.".into()).into());
                }
                for (slot, runtime) in releases {
                    self.executor.force_release_slot(self.project_id, slot, runtime)
                        .await.map_err(QueueError::Unavailable)?;
                }
                // Do not chase a replaced runtime or retry an unknown outcome.
                let store::CompletedCleanup::Deleted(ids) = cleanup()? else {
                    return Err(store::StoreError::Conflict("Runtime ownership changed during Done cleanup; refresh before trying again.".into()).into());
                };
                ids
            }
        };
        for id in &deleted_ids {
            self.retry_tasks.remove(id);
            self.executor.clear_task(*id, None);
        }
        Ok(CleanupCompletedResponse { deleted_ids })
    }

    async fn set_status(
        &mut self,
        id: Uuid,
        status: Status,
    ) -> Result<TaskStatusResult, QueueError> {
        let current = store::get_in(&self.database, self.project_id, id)?;
        store::require_managed_task(&current)?;
        routing::protect_task_in(&self.database, self.project_id, id)?;
        if status == Status::Doing {
            return self.start_task(current).await;
        }
        if current.status != status {
            self.cancel(id).await?;
        }
        let task = store::set_status_in(&self.database, self.project_id, id, status)?;
        self.retry_tasks.remove(&id);
        if let Err(error) = self.launch() {
            self.record_error(&error);
        }
        Ok(TaskStatusResult::Task(task))
    }

    async fn start_task(&mut self, current: Task) -> Result<TaskStatusResult, QueueError> {
        self.require_admission()?;
        store::require_managed_task(&current)?;
        store::require_fifo_manual(&current)?;
        if let Some(id) = current.agent_id {
            if store::get_managed_agent_in(&self.database, self.project_id, id)?.paused {
                return Err(store::StoreError::ManagedAgentConflict(
                    "Play the assigned agent before starting this task.".into(),
                )
                .into());
            }
        }
        crate::project_binding::require_ready(&self.database, self.project_id)?;
        self.executor
            .verify_project(self.project_id)
            .await
            .map_err(QueueError::Unavailable)?;
        presence::require_task_eligible(&self.database, &current)?;
        // Reject unrelated ownership before signalling cancellation or changing playback.
        if current.task_kind == TaskKind::AskUser {
            store::require_dialog_rebound_in(&self.database, self.project_id, current.id)?;
        }
        workflow::require_reconciled_in(&self.database, self.project_id)?;
        if self.workflow_run.is_some()
            || self.workflow_active.is_some()
            || self.list_active.is_some()
        {
            return Err(WorkflowError::Conflict(
                "A workflow owns the execution slot; complete or cancel it before starting a task."
                    .into(),
            )
            .into());
        }
        if self.routing_active.is_some()
            || routing::pending_plain_in(&self.database, self.project_id)?.is_some()
        {
            return Err(WorkflowError::Conflict(
                "A connection operation or unresolved decision owns the execution slot.".into(),
            )
            .into());
        }
        if let Some(active) = self.active.get(&current.id) {
            if self.pending_completions.contains_key(&CompletionOwner::Task(current.id)) {
                return Err(Self::completion_pending());
            }
            if active.kind != ActiveKind::PromptUserToCompleteTask && active.handle.is_none() {
                return Err(QueueError::Unavailable(
                    "Owned task cleanup is incomplete; playback remains paused.".into(),
                ));
            }
            if presence::ordinary_human(&current)
                && presence::get(&self.database)?.mode == UserMode::Afk
            {
                let deleted = self.delete_afk_active(current.id).await?;
                if let Err(error) = self.launch() {
                    self.record_error(&error);
                }
                self.publish();
                return Ok(TaskStatusResult::Deleted { deleted });
            }
            // In particular, do not resume an intentionally paused human interaction.
            return Ok(TaskStatusResult::Task(current));
        }
        let predecessor =
            store::preflight_start_task_in(&self.database, self.project_id, current.id)?;
        let owned = predecessor
            .as_ref()
            .filter(|task| self.active.contains_key(&task.id))
            .map(|task| task.id);
        let expected_attempt = owned.map(|id| self.active_attempt(id)).transpose()?;
        if predecessor.as_ref().is_some_and(|task| {
            task.execution_state == ExecutionState::Running && owned != Some(task.id)
        }) {
            return Err(store::StoreError::RunningConflict.into());
        }
        // Readiness is an admission barrier, not a reason to interrupt the current owner.
        // The store rechecks it in the fenced start transaction after cleanup.
        store::require_prerequisites_in(&self.database, self.project_id, current.id)?;
        if presence::ordinary_human(&current)
            && presence::get(&self.database)?.mode == UserMode::Afk
        {
            store::require_not_prerequisite_in(&self.database, self.project_id, current.id)?;
        }
        self.require_usage_available()?;
        self.executor
            .ready()
            .await
            .map_err(QueueError::Unavailable)?;
        self.require_usage_available()?;
        if let Some(id) = owned {
            self.cleanup_active(id).await?;
        }
        let subtasks = owned.map(|id| self.executor.subtask_snapshot(id).unwrap_or_default());
        // Cleanup and the durable claim are a single serialized request: completion cannot
        // race ahead to promote a different successor, even if the HTTP client disconnects.
        let task = match store::start_task_in(
            &self.database,
            self.project_id,
            current.id,
            predecessor.map(|task| task.id),
            expected_attempt,
            subtasks.as_deref(),
        ) {
            Ok(task) => task,
            Err(error) => {
                let error = QueueError::from(error);
                self.record_error(&error);
                return Err(error);
            }
        };
        if let Some(active) = owned.and_then(|id| self.remove_active(id)) {
            self.executor
                .clear_task(active.id, active.task.execution_attempt);
        }
        self.state.error = None;
        self.reconciled_completion_error = None;
        self.state.playing = true;
        self.executor.set_dispatch_paused(self.project_id, false);
        match &task {
            TaskStatusResult::Task(task) => self.launch_claimed(task.clone())?,
            TaskStatusResult::Deleted { .. } => {
                if let Err(error) = self.launch() {
                    self.record_error(&error);
                }
                self.publish();
            }
        }
        Ok(task)
    }

    async fn answer_question(
        &mut self,
        id: Uuid,
        answer: QuestionAnswer,
    ) -> Result<Question, QueueError> {
        let question = questions::get(&self.database, id)?;
        if question.project_id != Some(self.project_id) {
            return Err(
                WorkflowError::Conflict("Question belongs to a different project".into()).into(),
            );
        }
        if question.status == QuestionStatus::Answered {
            return Ok(questions::reserve(&self.database, id, &answer)?);
        }
        answer.validate(&question)?;
        match &question.source {
            QuestionSource::PromptUserToCompleteTask { task_id, .. } => {
                if !self.active.values().any(|active| {
                    active.id == *task_id && active.kind == ActiveKind::PromptUserToCompleteTask
                }) {
                    return Err(WorkflowError::Conflict(
                        "Human activation is not owned by this backend".into(),
                    )
                    .into());
                }
            }
            QuestionSource::Omp { .. } => {
                self.require_usage_available()?;
                let bound_task = questions::bound_task(&self.database, id)?;
                if !self.active.values().any(|active| {
                    bound_task == Some(active.id)
                        && active.handle.is_some()
                        && (matches!(active.kind, ActiveKind::AskUser)
                            || is_human_checkpoint(&active.task))
                }) {
                    return Err(WorkflowError::Conflict(
                        "Bound OMP task is no longer active".into(),
                    )
                    .into());
                }
            }
            QuestionSource::Manual { run_id, attempt_id } => {
                if !self.workflow_active.as_ref().is_some_and(|active| {
                    active.run_id == *run_id
                        && active.attempt_id == *attempt_id
                        && !active.cleanup_incomplete
                        && active.handle.is_none()
                        && active.task.is_none()
                }) {
                    return Err(WorkflowError::Conflict(
                        "Manual attempt is not owned by this backend".into(),
                    )
                    .into());
                }
            }
            QuestionSource::Routing { .. } => {
                if self.workflow_completion_pending() {
                    return Err(Self::completion_pending());
                }
                if !self.active.is_empty()
                    || self.routing_active.is_some()
                    || self
                        .workflow_active
                        .as_ref()
                        .is_some_and(|a| a.handle.is_some() || a.task.is_some())
                {
                    return Err(WorkflowError::Conflict("Wait for the owned execution to finish before resolving this deferred decision.".into()).into());
                }
            }
        }
        let reserved = questions::reserve(&self.database, id, &answer)?;
        if reserved.status == QuestionStatus::Answered {
            return Ok(reserved);
        }
        let result = match (question.source, answer) {
            (
                QuestionSource::PromptUserToCompleteTask { task_id, .. },
                QuestionAnswer::PromptUserToCompleteTask { outcome, response },
            ) => self.finish_human_answer(task_id, outcome, response),
            (
                QuestionSource::Manual { run_id, attempt_id },
                QuestionAnswer::Manual { output, error },
            ) => self
                .complete_workflow(
                    run_id,
                    Completion {
                        attempt_id,
                        output,
                        error,
                    },
                )
                .map(|_| ()),
            (QuestionSource::Routing { decision_id }, QuestionAnswer::Routing { choice }) => {
                match routing::resolve_in(
                    &self.database,
                    self.project_id,
                    decision_id,
                    &choice,
                    false,
                ) {
                    Ok(decision) => self.after_decision(&decision),
                    Err(error) => Err(error.into()),
                }
            }
            _ => Err(WorkflowError::Validation("Answer kind does not match source".into()).into()),
        };
        // A successor launch may fail after the source receipt committed. Never report that
        // as failure of the already-winning answer or permit another answer to replace it.
        let current = questions::get(&self.database, id)?;
        if current.status == QuestionStatus::Answered {
            if let Err(error) = result {
                self.record_error(&error);
            }
            return Ok(current);
        }
        if result.is_err() {
            questions::release_reservation(&self.database, id)?;
        }
        result?;
        Err(
            WorkflowError::Conflict("Source transition did not commit its question receipt".into())
                .into(),
        )
    }
    fn finish_human_answer(
        &mut self,
        id: Uuid,
        outcome: HumanOutcome,
        response: Option<String>,
    ) -> Result<(), QueueError> {
        if !self
            .active
            .values()
            .any(|active| active.id == id && active.kind == ActiveKind::PromptUserToCompleteTask)
        {
            return Err(
                WorkflowError::Conflict("Human activation is no longer active".into()).into(),
            );
        }
        let result = match outcome {
            HumanOutcome::Finished => ExecutionResult::success(
                response
                    .map(|response| format!("Completed by the human.\n\n{response}"))
                    .unwrap_or_else(|| "Completed by the human.".into()),
            ),
            HumanOutcome::CannotComplete => ExecutionResult::retry(
                response
                    .map(|response| {
                        format!("The human reported that the task cannot be completed: {response}")
                    })
                    .unwrap_or_else(|| {
                        "The human reported that the task cannot be completed.".into()
                    }),
            ),
        };
        self.finish(id, &result)
    }

    async fn create_managed_agent(
        &self,
        input: CreateManagedAgent,
        herdr: Herdr,
    ) -> Result<ManagedAgent, QueueError> {
        self.require_admission()?;
        let input = input.normalize().map_err(store::StoreError::from)?;
        let project =
            crate::project_binding::authorize(&self.database, &herdr, self.project_id).await?;
        // Refuse a full roster even when the external model catalog is offline.
        // The insert rechecks under BEGIN IMMEDIATE after discovery.
        store::require_agent_capacity_in(&self.database, self.project_id)?;
        let cwd =
            std::path::Path::new(project.workspace_binding.cwd.as_deref().expect("ready cwd"));
        let catalog = crate::model_catalog::discover(Some(cwd))
            .await
            .map_err(QueueError::Unavailable)?;
        if !catalog["models"].as_array().is_some_and(|models| {
            models
                .iter()
                .any(|model| model["selector"].as_str() == Some(input.model.as_str()))
        }) {
            return Err(store::StoreError::from(crate::types::ValidationError::new(
                "model must be an exact credential-available selector from /api/models",
            ))
            .into());
        }
        let agent = store::create_managed_agent_in(&self.database, self.project_id, input)?;
        if let Err(error) = self.executor.provision_managed_agent(agent.clone()).await {
            // A failed acquisition may still own an uncertain native effect.
            // Never erase its roster identity while cleanup remains unconfirmed.
            if let Err(cleanup) =
                store::delete_managed_agent_in(&self.database, self.project_id, agent.id)
            {
                return Err(QueueError::Unavailable(format!(
                    "{error} Agent {} retained for readback and cleanup: {cleanup}",
                    agent.id
                )));
            }
            return Err(QueueError::Unavailable(error));
        }
        Ok(agent)
    }

    async fn delete_managed_agent(&mut self, id: Uuid) -> Result<(), QueueError> {
        store::get_managed_agent_in(&self.database, self.project_id, id)?;
        // Close admission for this owner before draining its exact executions.
        // Unrelated owners retain their permission and project playback intent.
        store::control_managed_agent_in(
            &self.database,
            self.project_id,
            id,
            ControlManagedAgent { playing: false },
        )?;
        self.retire_paused_managed_agent(id).await
    }

    async fn retire_paused_managed_agent(&mut self, id: Uuid) -> Result<(), QueueError> {
        self.executor.set_agent_paused(self.project_id, id, true);
        store::retire_managed_native_projections(&self.database, self.project_id, id)?;
        let playing = self.state.playing;
        let owned: Vec<_> = self
            .active
            .values()
            .filter(|active| active.task.agent_id == Some(id))
            .map(|active| active.id)
            .collect();
        for task in owned {
            self.cancel(task).await?;
            self.retry_tasks.remove(&task);
        }
        if let Some(run) = self
            .workflow_active
            .as_ref()
            .filter(|active| {
                active
                    .task
                    .as_ref()
                    .is_some_and(|task| task.agent_id == Some(id))
            })
            .map(|active| active.run_id)
        {
            self.stop_workflow(
                run,
                "Assigned agent deleted; interrupted work is retained.",
                false,
            )
            .await?;
        }
        self.executor
            .release_managed_agent(self.project_id, id)
            .await
            .map_err(QueueError::Unavailable)?;
        store::delete_managed_agent_in(&self.database, self.project_id, id)?;
        self.state.playing = playing;
        self.launch()?;
        self.publish();
        Ok(())
    }

    async fn delete_owned_runtime(
        &mut self,
        slot: String,
        runtime: Uuid,
    ) -> Result<(), QueueError> {
        store::require_runtime_identity(&self.database, self.project_id, &slot, runtime)?;
        if let Some(owner) = slot
            .strip_prefix("agent:")
            .and_then(|value| Uuid::parse_str(value).ok())
        {
            return self.delete_managed_agent(owner).await;
        }
        let playing = self.state.playing;
        let tasks: Vec<_> = store::list_in(&self.database, self.project_id)?
            .into_iter()
            .filter(|task| {
                task.native_source.is_none() && task.owns_agent() && task.agent_slot() == slot
            })
            .collect();
        for task in &tasks {
            self.cancel(task.id).await?;
            self.retry_tasks.remove(&task.id);
        }
        if let Some(run) = self
            .workflow_active
            .as_ref()
            .filter(|active| {
                active
                    .task
                    .as_ref()
                    .is_some_and(|task| task.agent_slot() == slot)
            })
            .map(|active| active.run_id)
        {
            self.stop_workflow(
                run,
                "Native runtime deleted; interrupted work is retained.",
                false,
            )
            .await?;
        }
        if let Ok((model, task_id)) = serde_json::from_str::<(Option<String>, Option<Uuid>)>(&slot)
        {
            if let Some(active) = self
                .routing_active
                .as_mut()
                .filter(|active| task_id == Some(active.id))
            {
                active.cancelled = true;
                active.cancellation.send_replace(true);
                if let Some(handle) = active.handle.take() {
                    let result = handle.await.unwrap_or_else(|_| {
                        ExecutionResult::cleanup_failure(
                            "Connection worker stopped during native deletion; ownership retained",
                        )
                    });
                    self.finish_routing(result)?;
                }
                if self.routing_active.is_some() {
                    return Err(QueueError::Unavailable(
                        "Connection cleanup is incomplete; native ownership retained.".into(),
                    ));
                }
            }
            if task_id.is_none()
                && let Some(active) = self
                    .list_active
                    .as_mut()
                    .filter(|active| model.as_deref() == Some(active.model.as_str()))
            {
                active.cancellation.send_replace(true);
                if let Some(handle) = active.handle.take() {
                    let result = handle.await.unwrap_or_else(|_| {
                        ExecutionResult::cleanup_failure(
                            "Orchestrator stopped during native deletion; ownership retained",
                        )
                    });
                    self.finish_list_operation(
                        result,
                        Some("Orchestration cancelled by explicit native owner deletion."),
                    )
                    .await;
                }
                if self.list_active.is_some() {
                    return Err(QueueError::Unavailable(
                        "Orchestration cleanup is incomplete; native ownership retained.".into(),
                    ));
                }
            }
        }
        self.executor
            .force_release_slot(self.project_id, slot.clone(), runtime)
            .await
            .map_err(QueueError::Unavailable)?;
        store::retire_native_runtime_tasks(&self.database, self.project_id, &slot, runtime, &tasks)?;
        self.state.playing = playing;
        self.launch()?;
        self.publish();
        Ok(())
    }

    async fn update_managed_agent(
        &mut self,
        id: Uuid,
        input: UpdateManagedAgent,
    ) -> Result<ManagedAgent, QueueError> {
        let input = input.normalize().map_err(store::StoreError::from)?;
        store::get_managed_agent_in(&self.database, self.project_id, id)?;
        self.executor
            .select_managed_model(self.project_id, id, input.model.clone())
            .await?;
        let agent = store::update_managed_agent_in(&self.database, self.project_id, id, input)?;
        for active in self
            .active
            .values_mut()
            .filter(|active| active.task.agent_id == Some(id))
        {
            active.task.model = Some(agent.model.clone());
            active.task.assigned_agent = Some(agent.clone());
        }
        self.publish();
        Ok(agent)
    }

    async fn create(&mut self, input: CreateTask, _herdr: Herdr) -> Result<Task, QueueError> {
        self.require_admission()?;
        let task = store::prepare_task_in(&self.database, self.project_id, input)?;
        self.provision_batch(std::slice::from_ref(&task)).await?;
        if let Err(error) = store::insert_prepared_in(&self.database, std::slice::from_ref(&task)) {
            self.executor
                .release(task.clone())
                .await
                .map_err(QueueError::Unavailable)?;
            return Err(error.into());
        }
        if let Err(error) = self.launch() {
            self.record_error(&error);
        }
        Ok(store::get_in(&self.database, self.project_id, task.id)?)
    }

    async fn duplicate(&mut self, id: Uuid) -> Result<Task, QueueError> {
        self.require_admission()?;
        let task = store::prepare_duplicate_in(&self.database, self.project_id, id)?;
        self.provision_batch(std::slice::from_ref(&task)).await?;
        if let Err(error) = store::insert_duplicate_in(&self.database, self.project_id, id, &task) {
            self.executor
                .release(task.clone())
                .await
                .map_err(QueueError::Unavailable)?;
            return Err(error.into());
        }
        if let Err(error) = self.launch() {
            self.record_error(&error);
        }
        Ok(store::get_in(&self.database, self.project_id, task.id)?)
    }

    async fn save_connection(
        &mut self,
        id: Option<Uuid>,
        input: SaveBody,
    ) -> Result<Connection, QueueError> {
        let replays = routing::prepare_replays_in(&self.database, self.project_id, &input)?;
        if !replays.tasks.is_empty() {
            self.require_admission()?;
        }
        self.provision_batch(&replays.tasks).await?;
        match routing::save_with_replays_in(&self.database, self.project_id, id, input, &replays) {
            Ok(connection) => {
                if let Err(error) = self.launch() {
                    self.record_error(&error);
                }
                Ok(connection)
            }
            Err(error) => {
                // The store transaction rolled back both tasks and references.
                // Release every provisioned slot, even if one cleanup fails.
                let mut cleanup_errors = Vec::new();
                for task in replays.tasks.iter().rev() {
                    if let Err(cleanup) = self.executor.release(task.clone()).await {
                        cleanup_errors.push(format!("Ownership retained: {cleanup}"));
                    }
                }
                if cleanup_errors.is_empty() {
                    Err(error.into())
                } else {
                    Err(QueueError::Unavailable(format!(
                        "{error} {}",
                        cleanup_errors.join(" ")
                    )))
                }
            }
        }
    }

    async fn provision_batch(&self, tasks: &[Task]) -> Result<(), QueueError> {
        for (index, task) in tasks.iter().enumerate() {
            if !task.owns_agent() {
                continue;
            }
            if let Err(error) = self.executor.provision(task.clone()).await {
                let mut errors = vec![error];
                for provisioned in tasks[..=index].iter().rev() {
                    if !provisioned.owns_agent() {
                        continue;
                    }
                    if let Err(cleanup) = self.executor.release(provisioned.clone()).await {
                        errors.push(format!("Ownership retained: {cleanup}"));
                    }
                }
                return Err(QueueError::Unavailable(errors.join(" ")));
            }
        }
        Ok(())
    }

    async fn prepare_list(
        &mut self,
        input: CreateTaskList,
        herdr: Herdr,
    ) -> Result<CreateTaskList, QueueError> {
        self.require_admission()?;
        crate::project_binding::authorize(&self.database, &herdr, self.project_id).await?;
        self.require_usage_available()?;
        self.state.playing = false;
        if self.workflow_run.is_none()
            && !self.active.values().any(|active| {
                matches!(
                    active.kind,
                    ActiveKind::PromptUserToCompleteTask | ActiveKind::AskUser
                )
            })
        {
            self.executor.set_dispatch_paused(self.project_id, true);
        }
        self.publish();
        if !self.active.is_empty()
            || self.workflow_run.is_some()
            || self.workflow_active.is_some()
            || self.list_active.is_some()
        {
            return Err(QueueError::Unavailable(
                "Playback is paused. Wait for the active task to finish before creating a list."
                    .into(),
            ));
        }
        workflow::require_reconciled_in(&self.database, self.project_id)?;
        if self.routing_active.is_some()
            || routing::pending_plain_in(&self.database, self.project_id)?.is_some()
        {
            return Err(WorkflowError::Conflict(
                "A connection operation or decision owns the queue.".into(),
            )
            .into());
        }
        self.executor
            .ready()
            .await
            .map_err(QueueError::Unavailable)?;
        let mut input = input.normalize().map_err(store::StoreError::from)?;
        let project = crate::project_binding::require_ready(&self.database, self.project_id)?;
        input.space_id = project
            .workspace_binding
            .workspace_id
            .expect("ready workspace");
        input.space_name = project.workspace_binding.observed_name;
        self.require_usage_available()?;
        Ok(input)
    }

    async fn finish_list(&mut self, result: ExecutionResult) -> Result<TaskList, QueueError> {
        if !result.cleanup_complete {
            let error = result
                .error
                .unwrap_or_else(|| "Orchestration cleanup is incomplete.".into());
            self.state.error = Some(error.clone());
            self.publish();
            return Err(QueueError::Unavailable(error));
        }
        if !result.success {
            let error = result
                .error
                .unwrap_or_else(|| "The Orchestrator did not create a task list.".into());
            self.state.error = Some(error.clone());
            self.publish();
            return Err(QueueError::Unavailable(error));
        }
        if result.generated_tasks.is_empty() {
            return Err(QueueError::Unavailable(
                "The Orchestrator returned an empty task list.".into(),
            ));
        }
        let prepared = result
            .generated_tasks
            .into_iter()
            .map(|input| store::prepare_task_in(&self.database, self.project_id, input))
            .collect::<Result<Vec<_>, _>>()?;
        self.provision_batch(&prepared).await?;
        if let Err(error) = store::insert_prepared_in(&self.database, &prepared) {
            for task in prepared {
                self.executor
                    .release(task)
                    .await
                    .map_err(QueueError::Unavailable)?;
            }
            return Err(error.into());
        }
        let mut tasks = store::snapshot_in(&self.database, self.project_id)?;
        tasks
            .tasks
            .retain(|task| prepared.iter().any(|created| created.id == task.id));
        self.state.error = None;
        self.publish();
        Ok(tasks)
    }

    async fn finish_list_operation(&mut self, result: ExecutionResult, cancellation: Option<&str>) {
        let cleanup_complete = result.cleanup_complete;
        let result = if let Some(reason) = cancellation.filter(|_| cleanup_complete) {
            ExecutionResult::failure(reason)
        } else {
            result
        };
        let result = self.finish_list(result).await;
        if let Some(active) = self.list_active.as_mut() {
            active.handle = None;
            if let Some(reply) = active.reply.take() {
                let _ = reply.send(result);
            }
        }
        if cleanup_complete {
            self.list_active = None;
        }
    }

    async fn update(
        &mut self,
        id: Uuid,
        input: UpdateTask,
        _herdr: Herdr,
    ) -> Result<Task, QueueError> {
        let input = input.normalize().map_err(store::StoreError::from)?;
        routing::protect_task_in(&self.database, self.project_id, id)?;
        if self.active.values().any(|active| active.id == id) {
            return Err(store::StoreError::RunningConflict.into());
        }
        let old = store::get_in(&self.database, self.project_id, id)?;
        if old.execution_state == ExecutionState::Running {
            return Err(store::StoreError::RunningConflict.into());
        }
        let updated = store::preview_update_in(&self.database, self.project_id, id, input.clone())?;
        let changed =
            old.agent_slot() != updated.agent_slot() || old.owns_agent() != updated.owns_agent();
        if changed {
            self.require_admission()?;
            self.provision_batch(std::slice::from_ref(&updated)).await?;
            if let Err(error) = self.executor.release(old.clone()).await {
                self.executor
                    .release(updated)
                    .await
                    .map_err(QueueError::Unavailable)?;
                return Err(QueueError::Unavailable(error));
            }
        }
        match store::update_in(&self.database, self.project_id, id, input) {
            Ok(task) => {
                if let Err(error) = self.launch() {
                    self.record_error(&error);
                }
                Ok(task)
            }
            Err(error) => {
                if changed {
                    self.executor
                        .release(updated)
                        .await
                        .map_err(QueueError::Unavailable)?;
                    self.provision_batch(std::slice::from_ref(&old)).await?;
                }
                Err(error.into())
            }
        }
    }

    async fn change_context(
        &mut self,
        id: Uuid,
        context: Uuid,
        assign: bool,
    ) -> Result<Task, QueueError> {
        let old = store::get_in(&self.database, self.project_id, id)?;
        routing::protect_task_in(&self.database, self.project_id, id)?;
        store::require_managed_task(&old)?;
        if old.execution_state == ExecutionState::Running
            || self.active.values().any(|active| active.id == id)
        {
            return Err(store::StoreError::RunningConflict.into());
        }
        if assign {
            store::require_assignable_context_target(&old)?;
        }
        let reference = store::get_context_space(&self.database, context)?.reference();
        let mut updated = old.clone();
        if assign {
            if updated
                .context_spaces
                .iter()
                .any(|entry| entry.id == context)
            {
                return Ok(old);
            }
            updated.context_spaces.push(reference);
        } else {
            if !updated
                .context_spaces
                .iter()
                .any(|entry| entry.id == context)
            {
                return Err(store::StoreError::ContextAssignmentNotFound.into());
            }
            updated.context_spaces.retain(|entry| entry.id != context);
        }
        let changed = old.agent_slot() != updated.agent_slot();
        if changed {
            self.require_admission()?;
            self.provision_batch(std::slice::from_ref(&updated)).await?;
            if let Err(error) = self.executor.release(old.clone()).await {
                self.executor
                    .release(updated)
                    .await
                    .map_err(QueueError::Unavailable)?;
                return Err(QueueError::Unavailable(error));
            }
        }
        let result = if assign {
            store::assign_context_space_in(
                &self.database,
                self.project_id,
                id,
                AssignContextSpace {
                    context_space_id: context,
                },
            )
        } else {
            store::unassign_context_space_in(&self.database, self.project_id, id, context)
        };
        match result {
            Ok(task) => Ok(task),
            Err(error) => {
                if changed {
                    self.executor
                        .release(updated)
                        .await
                        .map_err(QueueError::Unavailable)?;
                    self.provision_batch(std::slice::from_ref(&old)).await?;
                }
                Err(error.into())
            }
        }
    }

    fn workflow_exclusive(&self, run: Option<Uuid>) -> Result<(), QueueError> {
        if self.routing_active.is_some()
            || routing::pending_plain_in(&self.database, self.project_id)?.is_some()
        {
            return Err(WorkflowError::Conflict(
                "A connection operation or unresolved ordinary decision owns the execution queue."
                    .into(),
            )
            .into());
        }
        if self.workflow_run.is_none() && self.workflow_active.is_none() {
            workflow::require_reconciled_in(&self.database, self.project_id)?;
        }
        if self.state.playing
            || !self.active.is_empty()
            || self.list_active.is_some()
            || self.workflow_run.is_some_and(|id| Some(id) != run)
            || self
                .workflow_active
                .as_ref()
                .is_some_and(|active| Some(active.run_id) != run)
        {
            return Err(WorkflowError::Conflict("Pause the plain queue and finish its active work; only one workflow may execute or wait at a time.".into()).into());
        }
        Ok(())
    }

    fn launch_workflow(&mut self, id: Uuid, step: bool) -> Result<(), QueueError> {
        if self.stopping.load(Ordering::Acquire) || self.workflow_completion_pending() {
            return Ok(());
        }
        let project = crate::project_binding::require_ready(&self.database, self.project_id)?;
        self.workflow_exclusive(Some(id))?;
        let afk = presence::get(&self.database)?.mode == UserMode::Afk;
        if !afk && self.workflow_active.is_none() {
            self.workflow_active = self.deferred_workflow_wait.take();
        }
        if self.workflow_active.is_some() {
            return Ok(());
        }
        let mut run = workflow::get_run_in(&self.database, self.project_id, id)?;
        if self.usage.snapshot().paused
            && !run.expired()
            && (!run.paused || step)
            && !run.terminal()
        {
            self.workflow_step_pending |= step;
            run.begin_usage_wait();
            workflow::save_run_in(&self.database, self.project_id, &run)?;
            return Ok(());
        }
        run.finish_usage_wait();
        let claimed = run.claim_with_presence(step, afk)?;
        // The durable claim is committed before spawning any external operation.
        let decision =
            routing::save_run_with_gate_in(&self.database, self.project_id, &run, &claimed)?;
        let Some((attempt_id, operation)) = claimed else {
            if run.paused || run.terminal() {
                self.workflow_run = None;
            }
            return Ok(());
        };
        self.workflow_run = Some(id);
        self.workflow_usage_completed = Duration::ZERO;
        let (cancellation, receiver) = watch::channel(false);
        let context = run.context(attempt_id);
        let mut task = None;
        let handle = match (operation, context) {
            (_, Err(error)) => Some(tokio::spawn(async move {
                ExecutionResult::failure(error.to_string())
            })),
            (Operation::Manual { .. }, Ok(_)) => None,
            (Operation::ConnectionGate { .. }, Ok(_)) => None,
            (Operation::Value { value }, Ok(_)) => Some(tokio::spawn(async move {
                ExecutionResult::success(value.to_string())
            })),
            (
                Operation::Command {
                    program,
                    args,
                    cwd: _,
                    timeout_seconds,
                },
                Ok(context),
            ) => {
                let executor = self.executor.clone();
                let project_id = self.project_id;
                let cwd = project.workspace_binding.cwd.clone();
                Some(tokio::spawn(async move {
                    if let Err(error) = executor.verify_project(project_id).await {
                        return ExecutionResult::operational_failure(error);
                    }
                    workflow::execute_command(
                        program,
                        args,
                        cwd,
                        timeout_seconds,
                        context,
                        Cancellation(receiver),
                    )
                    .await
                }))
            }
            (Operation::Task { task: input }, Ok(context)) => {
                let mut native =
                    workflow::native_task(self.project_id, input, attempt_id, &context);
                native.space_id = project.workspace_binding.workspace_id.clone();
                native.space_name = project.workspace_binding.observed_name.clone();
                // Published/run snapshots retain their original model. The named
                // owner's current policy controls its live root, not a stale copy.
                if native.agent_id.is_some() {
                    native.model = None;
                }
                match store::resolve_managed_agent_in(&self.database, &mut native) {
                    Ok(()) => {
                        let future = self
                            .executor
                            .execute(native.clone(), Cancellation(receiver));
                        task = Some(native);
                        Some(tokio::spawn(future))
                    }
                    Err(error) => Some(tokio::spawn(async move {
                        ExecutionResult::operational_failure(error.to_string())
                    })),
                }
            }
        };
        self.workflow_active = Some(ActiveWorkflow {
            run_id: id,
            attempt_id,
            cancellation,
            handle,
            task,
            cleanup_incomplete: false,
        });
        if let Some(decision) = decision {
            self.launch_decision(decision)?;
        }
        Ok(())
    }

    fn finish_workflow(&mut self, result: ExecutionResult) -> Result<(), QueueError> {
        self.finish_workflow_result(&result, None)
    }

    fn finish_workflow_result(
        &mut self,
        result: &ExecutionResult,
        receipt: Option<(u64, bool)>,
    ) -> Result<(), QueueError> {
        if let Some(active) = self.workflow_active.as_mut() {
            active.handle = None;
        }
        self.sync_workflow_usage()?;
        self.workflow_step_pending = false;
        let Some(active) = self.workflow_active.as_mut() else {
            return Ok(());
        };
        let mut run = workflow::get_run_in(&self.database, self.project_id, active.run_id)?;
        let (finished_at, recovering) = receipt.unwrap_or_else(|| (workflow::now_ms(), false));
        run.paused |= recovering || self.stopping.load(Ordering::Acquire);
        let expired = run.deadline_ms().is_some_and(|deadline| deadline <= finished_at);
        if !result.cleanup_complete {
            active.cleanup_incomplete = true;
            run.paused = true;
            run.error = Some(
                result
                    .error.clone()
                    .unwrap_or_else(|| "Workflow cleanup incomplete; ownership retained".into()),
            );
            run.event(
                "cleanup_incomplete",
                None,
                serde_json::json!({"attempt_id":active.attempt_id}),
            );
            workflow::save_run_in(&self.database, self.project_id, &run)?;
            return Err(WorkflowError::Conflict(
                "Workflow process cleanup incomplete; ownership retained.".into(),
            )
            .into());
        }
        let continue_task_failure = presence::get(&self.database)?.mode == UserMode::Afk
            && result.failure_kind == FailureKind::Task
            && !result.retry
            && !expired;
        let (output, error) = if expired {
            (None, Some("workflow time limit exhausted".into()))
        } else if !result.success || result.retry {
            (
                None,
                Some(result.error.clone().unwrap_or_else(|| {
                    "Native workflow task failed or requested reconciliation".into()
                })),
            )
        } else if result.output.len() > workflow::MAX_JSON_BYTES {
            (None, Some("Operation output exceeds 65536 bytes".into()))
        } else {
            match serde_json::from_str::<serde_json::Value>(&result.output) {
                Ok(output) => (Some(output), None),
                Err(error) => (
                    None,
                    Some(format!(
                        "Operation must return exactly one typed JSON value, not prose: {error}"
                    )),
                ),
            }
        };
        run.finish_with_policy(active.attempt_id, output, error, continue_task_failure)?;
        // Completion commits before either releasing ownership or claiming the next node.
        workflow::save_run_in(&self.database, self.project_id, &run)?;
        if active.task.is_some() {
            self.executor.clear_task(active.attempt_id, None);
        }
        self.workflow_active = None;
        if run.paused || run.terminal() {
            self.workflow_run = None;
        } else {
            self.launch_workflow(run.id, false)?;
        }
        Ok(())
    }

    async fn stop_workflow(
        &mut self,
        id: Uuid,
        reason: &str,
        interrupted: bool,
    ) -> Result<(), QueueError> {
        if self.workflow_completion_pending() {
            return Err(Self::completion_pending());
        }
        if self.workflow_active.is_none()
            && self
                .deferred_workflow_wait
                .as_ref()
                .is_some_and(|a| a.run_id == id)
        {
            self.workflow_active = self.deferred_workflow_wait.take();
        }
        if let Some(active) = self.routing_active.as_mut() {
            if !active.generation
                && routing::decision_in(&self.database, self.project_id, active.id)?.run_id
                    == Some(id)
            {
                active.cancelled = true;
                active.cancellation.send_replace(true);
                if let Some(handle) = active.handle.take() {
                    let result = handle.await.unwrap_or_else(|_| {
                        ExecutionResult::cleanup_failure(
                            "Connection worker stopped during workflow cancellation",
                        )
                    });
                    self.finish_routing(result)?;
                }
                if self.routing_active.is_some() {
                    return Err(WorkflowError::Conflict(
                        "Connection process cleanup incomplete; workflow ownership retained".into(),
                    )
                    .into());
                }
            }
        }
        if !interrupted {
            for decision in routing::decisions_in(&self.database, self.project_id)?
                .into_iter()
                .filter(|d| d.run_id == Some(id) && routing::blocking(d))
            {
                let d = routing::fail_decision_in(
                    &self.database,
                    self.project_id,
                    decision.id,
                    "cancelled",
                    reason,
                )?;
                self.release_cancelled_decision(&d);
            }
        }
        if !self
            .workflow_active
            .as_ref()
            .is_some_and(|active| active.run_id == id)
        {
            return Ok(());
        }
        let active = self.workflow_active.as_mut().unwrap();
        if active.cleanup_incomplete && active.task.is_none() {
            return Err(WorkflowError::Conflict("Uncertain command cleanup retains ownership; reconcile owned processes before restarting the backend.".into()).into());
        }
        active.cancellation.send_replace(true);
        let result = if let Some(handle) = active.handle.take() {
            handle.await.unwrap_or_else(|_| {
                ExecutionResult::cleanup_failure("Workflow worker stopped unexpectedly")
            })
        } else {
            ExecutionResult::failure(reason)
        };
        if let Some(task) = active.task.clone() {
            if let Err(error) = self.executor.cancel(task).await {
                return self.finish_workflow(ExecutionResult::cleanup_failure(error));
            }
        } else if !result.cleanup_complete {
            return self.finish_workflow(result);
        }
        // Prevent completion processing from dispatching another node during cancellation.
        let mut run = workflow::get_run_in(&self.database, self.project_id, id)?;
        run.paused = true;
        if interrupted {
            let waiting = run.interrupt_unfinished(reason)?;
            run.event("shutdown", None, serde_json::json!({}));
            workflow::save_run_in(&self.database, self.project_id, &run)?;
            if waiting.is_none() {
                if active.task.is_some() {
                    self.executor.clear_task(active.attempt_id, None);
                }
                self.workflow_active = None;
                self.workflow_run = None;
            }
            return Ok(());
        }
        workflow::save_run_in(&self.database, self.project_id, &run)?;
        self.finish_workflow(ExecutionResult::operational_failure(reason))?;
        if let Some(wait) = self.deferred_workflow_wait.take() {
            let mut run = workflow::get_run_in(&self.database, self.project_id, wait.run_id)?;
            if run
                .attempts
                .iter()
                .any(|a| a.id == wait.attempt_id && a.finished_at_ms.is_none())
            {
                run.finish(wait.attempt_id, None, Some(reason.into()))?;
                workflow::save_run_in(&self.database, self.project_id, &run)?;
            }
        }
        Ok(())
    }

    async fn control_workflow(
        &mut self,
        id: Uuid,
        control: Control,
    ) -> Result<WorkflowRun, QueueError> {
        if matches!(control.action, Action::Resume | Action::Step) {
            self.require_admission()?;
            crate::project_binding::require_ready(&self.database, self.project_id)?;
            self.executor
                .verify_project(self.project_id)
                .await
                .map_err(QueueError::Unavailable)?;
        }
        self.sync_workflow_usage()?;
        let mut run = workflow::get_run_in(&self.database, self.project_id, id)?;
        let revision = control
            .revision
            .map(|revision| {
                workflow::get_in(
                    &self.database,
                    self.project_id,
                    run.workflow_id,
                    Some(revision),
                )
            })
            .transpose()?;
        // Validate the complete mutation before cancelling any owned effect.
        let deferred_decision = self.workflow_run == Some(id)
            && self.routing_active.is_none()
            && routing::decisions_in(&self.database, self.project_id)?
                .iter()
                .any(|decision| decision.run_id == Some(id) && decision.status == "evaluating");
        let resume_owned = run.paused
            && self.executor.dispatch_paused(self.project_id)
            && self.workflow_active.as_ref().is_some_and(|active| {
                active.run_id == id
                    && !active.cleanup_incomplete
                    && (deferred_decision
                        || active.handle.is_some()
                        || self
                            .routing_active
                            .as_ref()
                            .is_some_and(|routing| !routing.generation && routing.handle.is_some()))
            });
        run.control_owned(&control, revision, resume_owned)?;
        if matches!(control.action, Action::Resume | Action::Step) && !resume_owned {
            self.workflow_exclusive(Some(id))?;
        }
        if control.action == Action::Cancel {
            self.stop_workflow(
                id,
                "Workflow cancelled; reconcile external effects before any new run",
                false,
            )
            .await?;
            // Cancellation may have completed an attempt. Keep that immutable history.
            run = workflow::get_run_in(&self.database, self.project_id, id)?;
            run.status = "cancelled".into();
            run.paused = true;
            run.event("control", None, serde_json::json!({"action":"cancel"}));
        }
        if matches!(control.action, Action::Pause | Action::Cancel)
            && (self.workflow_active.is_none() || deferred_decision)
        {
            run.finish_usage_wait();
        }
        workflow::save_run_in(&self.database, self.project_id, &run)?;
        match control.action {
            Action::Resume | Action::Step => {
                self.executor.set_dispatch_paused(self.project_id, false);
                self.workflow_step_pending = control.action == Action::Step;
                self.workflow_run = Some(id);
                if !resume_owned {
                    self.launch_workflow(id, control.action == Action::Step)?;
                } else if deferred_decision {
                    self.usage_changed()?;
                }
            }
            Action::Pause | Action::Cancel => {
                if self.workflow_run == Some(id) {
                    self.executor.set_dispatch_paused(self.project_id, true);
                }
                self.workflow_step_pending = false;
                if self.workflow_run == Some(id) && self.workflow_active.is_none() {
                    self.workflow_run = None;
                }
            }
            _ => {}
        }
        Ok(workflow::get_run_in(&self.database, self.project_id, id)?)
    }

    fn complete_workflow(
        &mut self,
        id: Uuid,
        completion: Completion,
    ) -> Result<WorkflowRun, QueueError> {
        let mut run = workflow::get_run_in(&self.database, self.project_id, id)?;
        let attempt = completion.attempt_id;
        if !run.complete(completion)? {
            return Ok(run);
        }
        if !self.workflow_active.as_ref().is_some_and(|active| {
            active.run_id == id
                && active.attempt_id == attempt
                && active.handle.is_none()
                && active.task.is_none()
        }) {
            return Err(WorkflowError::Conflict(
                "Manual attempt is not currently owned by this backend".into(),
            )
            .into());
        }
        workflow::save_run_in(&self.database, self.project_id, &run)?;
        self.workflow_active = None;
        if run.paused || run.terminal() {
            self.workflow_run = None;
        } else {
            self.launch_workflow(id, false)?;
        }
        Ok(workflow::get_run_in(&self.database, self.project_id, id)?)
    }

    async fn workflow_deadlines(&mut self) -> Result<(), QueueError> {
        if self.workflow_completion_pending() {
            return Ok(());
        }
        self.sync_workflow_usage()?;
        for id in workflow::expired_runs_in(&self.database, self.project_id)? {
            self.stop_workflow(id, "workflow time limit exhausted", false)
                .await?;
            let mut run = workflow::get_run_in(&self.database, self.project_id, id)?;
            if !run.terminal() {
                run.fail("workflow time limit exhausted");
                workflow::save_run_in(&self.database, self.project_id, &run)?;
            }
            if self.workflow_run == Some(id) {
                self.workflow_run = None;
            }
        }
        Ok(())
    }

    async fn shutdown(&mut self) -> Result<(), QueueError> {
        self.state.playing = false;
        if let Some(playback) = &mut self.playback {
            playback.set_playing(false);
        }
        self.publish();
        // Signal every owner before awaiting any one cleanup, so an unresponsive
        // task cannot leave its independent peers running during shutdown.
        for active in self.active.values() {
            active.cancellation.send_replace(true);
        }
        // Drain accepted results, not a second execution. A still-blocked
        // write fails shutdown rather than pretending the attempt was cancelled.
        let retryable: Vec<_> = self.pending_completions.iter()
            .filter_map(|(&owner, receipt)| Some((owner, receipt.retry_at?)))
            .collect();
        for (owner, when) in retryable {
            tokio::time::sleep_until(when).await;
            let receipt = self.pending_completions.remove(&owner).expect("shutdown receipt");
            self.persist_completion(owner, receipt, true).await;
        }
        if let Some(active) = self.list_active.as_mut() {
            active.cancellation.send_replace(true);
            if let Some(handle) = active.handle.take() {
                let result = handle.await.unwrap_or_else(|_| {
                    ExecutionResult::cleanup_failure(
                        "Orchestrator stopped during shutdown; ownership retained",
                    )
                });
                self.finish_list_operation(
                    result,
                    Some("Orchestration cancelled by backend shutdown."),
                )
                .await;
            }
            if self.list_active.is_some() {
                return Err(QueueError::Unavailable(
                    "Orchestration cleanup is incomplete; ownership retained.".into(),
                ));
            }
        }
        if let Some(active) = self.routing_active.as_mut() {
            active.cancelled = true;
            active.cancellation.send_replace(true);
            if let Some(handle) = active.handle.take() {
                let result = handle.await.unwrap_or_else(|_| {
                    ExecutionResult::cleanup_failure("Connection worker stopped during shutdown")
                });
                self.finish_routing(result)?;
            }
            if self.routing_active.is_some() {
                return Err(QueueError::Unavailable(
                    "Connection process cleanup is incomplete; shutdown ownership retained.".into(),
                ));
            }
        }
        if let Some(id) = self.workflow_run {
            self.stop_workflow(
                id,
                "Workflow interrupted by backend shutdown; reconcile before retrying",
                true,
            )
            .await?;
        }
        for active in self.active.values() {
            active.cancellation.send_replace(true);
        }
        let mut cleanup_error = None;
        for id in self.state.active_task_ids.clone() {
            if let Err(error) = self.cancel(id).await {
                cleanup_error.get_or_insert(error);
            }
        }
        // Bulk close cannot replace confirmation for an individual captured owner.
        // Retain uncertainty for an explicit shutdown retry after draining peers.
        if let Some(error) = cleanup_error {
            self.publish();
            return Err(error);
        }
        if self.close_executor {
            self.executor
                .close()
                .await
                .map_err(QueueError::Unavailable)?;
        } else {
            self.executor
                .close_project(self.project_id)
                .await
                .map_err(QueueError::Unavailable)?;
        }
        self.publish();
        Ok(())
    }

    async fn shutdown_requests(
        &mut self,
        mut reply: Reply<()>,
        receiver: &mut mpsc::Receiver<Request>,
    ) {
        loop {
            let result = self.shutdown().await;
            let complete = result.is_ok();
            if let Err(error) = &result {
                self.record_error(error);
            }
            if complete {
                self.shutdown_ack.store(true, Ordering::Release);
            }
            let _ = reply.send(result);
            if complete {
                return;
            }
            // Cleanup failure retains this actor and its ownership. Only an
            // explicit shutdown retry may proceed; no queued mutation or wake
            // event may resume execution while cleanup remains ambiguous.
            loop {
                match receiver.recv().await {
                    Some(Request::Shutdown(next)) => {
                        reply = next;
                        break;
                    }
                    Some(request) => request.reject(QueueError::Unavailable(
                        self.state.error.clone().unwrap_or_else(|| {
                            "Project cleanup is incomplete; retry deletion after resolving ownership.".into()
                        }),
                    )),
                    None => return,
                }
            }
        }
    }

    async fn run(mut self, mut receiver: mpsc::Receiver<Request>, recover: bool) {
        match store::list_managed_agents_in(&self.database, self.project_id) {
            Ok(roster) => {
                for agent in roster.agents {
                    self.executor
                        .set_agent_paused(self.project_id, agent.id, agent.paused);
                }
            }
            Err(error) => {
                self.record_error(&error.into());
                return;
            }
        }
        // Failure to read durable admission authority is fail-closed.
        let held = match self.maintenance_held() {
            Ok(held) => held,
            Err(error) => {
                self.state.error = Some(error.to_string());
                self.publish();
                return;
            }
        };
        // A cleanly closed queue needs no crash recovery or replay of external
        // effects. Reconciliation restores a paused actor, not playback intent.
        if recover {
            if let Err(error) = routing::recover_in(&self.database, self.project_id) {
                self.record_error(&error.into());
                return;
            }
            match workflow::recover_in(&self.database, self.project_id) {
                Ok(Some((run_id, attempt_id))) => {
                    let (cancellation, _) = watch::channel(false);
                    self.workflow_run = Some(run_id);
                    self.workflow_active = Some(ActiveWorkflow {
                        run_id,
                        attempt_id,
                        cancellation,
                        handle: None,
                        task: None,
                        cleanup_incomplete: false,
                    });
                }
                Ok(None) => {}
                Err(error) => {
                    self.record_error(&error.into());
                    return;
                }
            }
            if !held && !self.stopping.load(Ordering::Acquire) {
                // Maintenance restart does not recreate agents or replay reservations.
                if let Err(error) = self.executor.ready().await {
                    if self.state.error.is_none() {
                        self.state.error = Some(error);
                        self.publish();
                    }
                } else if let Err(error) = self.reconcile_managed_agents().await {
                    self.record_error(&error);
                } else if let Err(error) = self.reconcile_task_agents().await {
                    self.record_error(&error);
                }
                // Replay reservations only through the recovered owner/source guard.
                match questions::reservations(&self.database, self.project_id) {
                    Ok(reservations) => {
                        for (id, answer) in reservations {
                            if let Err(error) = self.answer_question(id, answer).await {
                                self.record_error(&error);
                            }
                        }
                    }
                    Err(error) => self.record_error(&error.into()),
                }
            }
            if self.state.user_presence.mode == UserMode::Afk {
                if let Err(error) = self.presence_changed().await {
                    self.record_error(&error);
                }
            }
        }
        let mut next_deadline = None;
        let mut refresh_deadline = true;
        let mut deadline_retry = None;
        let mut usage_check = None;
        let mut usage_changes = self.usage.subscribe();
        let mut usage_open = true;
        let mut roster_check = tokio::time::interval(Duration::from_secs(5));
        roster_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            if let Err(error) = self.sync_playback_inhibition() {
                if let Some(playback) = &mut self.playback {
                    playback.set_playing(false);
                }
                self.record_error(&error);
            }
            if refresh_deadline {
                match workflow::next_deadline_in(&self.database, self.project_id) {
                    Ok(deadline) => {
                        next_deadline = deadline;
                        deadline_retry = None;
                    }
                    Err(error) => {
                        self.record_error(&error.into());
                        deadline_retry =
                            Some(tokio::time::Instant::now() + Duration::from_millis(100));
                    }
                }
            }
            let now = tokio::time::Instant::now();
            if self.workflow_usage_task().is_some() {
                usage_check.get_or_insert(now + Duration::from_millis(100));
            } else {
                usage_check = None;
            }
            // SQLite deadlines use wall time. Recheck that clock only while a
            // deadline exists; these checks do not open the database.
            let deadline_check = next_deadline.filter(|_| !self.workflow_completion_pending()).map(|deadline| {
                now + Duration::from_millis(deadline.saturating_sub(workflow::now_ms()).min(100))
            });
            let pending = self.pending_completions.iter()
                .filter_map(|(&owner, receipt)| Some((owner, receipt.retry_at?)))
                .min_by_key(|&(_, when)| when);
            let completion_wake = async {
                match pending {
                    Some((owner, when)) => {
                        tokio::time::sleep_until(when).await;
                        owner
                    }
                    None => std::future::pending().await,
                }
            };
            let wake_at =
                deadline_retry.or_else(|| deadline_check.into_iter().chain(usage_check).min());
            let deadline_wake = async {
                match wake_at {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            // Every actor event may commit a workflow transition, including a
            // failed request after partial cleanup. Reload before sleeping again.
            refresh_deadline = true;
            let finished = std::future::poll_fn(|context| {
                // Poll borrowed handles only: losing a select race must not drop
                // any task's JoinHandle or completion authority.
                for (id, active) in &mut self.active {
                    if let Some(handle) = active.handle.as_mut() {
                        if let std::task::Poll::Ready(result) = Pin::new(handle).poll(context) {
                            return std::task::Poll::Ready((*id, result));
                        }
                    }
                }
                std::task::Poll::Pending
            });
            let workflow_finished = async {
                match self
                    .workflow_active
                    .as_mut()
                    .and_then(|active| active.handle.as_mut())
                {
                    Some(handle) => handle.await,
                    None => std::future::pending().await,
                }
            };
            let routing_finished = async {
                match self
                    .routing_active
                    .as_mut()
                    .and_then(|active| active.handle.as_mut())
                {
                    Some(handle) => handle.await,
                    None => std::future::pending().await,
                }
            };
            let list_finished = async {
                match self
                    .list_active
                    .as_mut()
                    .and_then(|active| active.handle.as_mut())
                {
                    Some(handle) => handle.await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                owner = completion_wake => {
                    let receipt = self.pending_completions.remove(&owner).expect("scheduled receipt");
                    self.persist_completion(owner, receipt, true).await;
                }
                _ = roster_check.tick(), if !self.stopping.load(Ordering::Acquire) => {
                    if let Err(error) = self.reconcile_managed_agents().await {
                        // Repair is not Play/Pause and must not launch or replay work.
                        self.state.error = Some(error.to_string());
                        self.publish();
                    }
                    refresh_deadline = false;
                }
                result = list_finished => {
                    self.finish_list_operation(result.unwrap_or_else(|_| {
                        ExecutionResult::cleanup_failure("Orchestrator stopped unexpectedly; ownership retained")
                    }), None).await;
                }
                changed = usage_changes.changed(), if usage_open => {
                    usage_open = changed.is_ok();
                    if self.state.playing || self.workflow_run.is_some() || self.workflow_active.is_some() {
                        if let Err(error) = self.usage_changed() { self.record_error(&error); }
                    } else {
                        // A usage telemetry sample cannot launch an idle, paused
                        // project. Publish it without opening a database connection.
                        self.publish();
                        refresh_deadline = false;
                    }
                }
                result = routing_finished => {
                    let result = result.unwrap_or_else(|_| ExecutionResult::cleanup_failure("Connection executor stopped unexpectedly; ownership retained"));
                    let active = self.routing_active.as_mut().expect("polled Connection");
                    active.handle = None;
                    let owner = CompletionOwner::Routing(active.id);
                    self.accept_completion(owner, result).await;
                }
                result = workflow_finished => {
                    let result = result.unwrap_or_else(|_| ExecutionResult::cleanup_failure("Workflow executor stopped unexpectedly; ownership retained"));
                    let active = self.workflow_active.as_mut().expect("polled workflow");
                    active.handle = None;
                    let owner = CompletionOwner::Workflow(active.attempt_id);
                    self.accept_completion(owner, result).await;
                }
                _ = deadline_wake => {
                    let usage_due = usage_check.is_some_and(|at| at <= tokio::time::Instant::now());
                    if usage_due {
                        usage_check = Some(tokio::time::Instant::now() + Duration::from_millis(100));
                    }
                    if deadline_retry.is_some() {
                        // Retry the failed read on the next loop, not in a hot spin.
                    } else if usage_due || next_deadline.is_some_and(|deadline| deadline <= workflow::now_ms()) {
                        if let Err(error) = self.workflow_deadlines().await {
                            self.record_error(&error);
                            deadline_retry = Some(tokio::time::Instant::now() + Duration::from_millis(100));
                            refresh_deadline = false;
                        }
                    } else {
                        refresh_deadline = false;
                    }
                }
                (id, result) = finished => {
                    let result = result.unwrap_or_else(|_| ExecutionResult::cleanup_failure("The task executor stopped unexpectedly; process cleanup is required."));
                    self.active.get_mut(&id).expect("polled task").handle = None;
                    self.accept_completion(CompletionOwner::Task(id), result).await;
                }
                request = receiver.recv() => {
                    if matches!(
                        request.as_ref(),
                        Some(
                            Request::Workflows(_) | Request::Workflow(..)
                            | Request::WorkflowRuns(_) | Request::WorkflowRun(..)
                            | Request::ManagedAgents(_) | Request::ManagedAgent(..)
                            | Request::Connections(_) | Request::Connection(..)
                            | Request::ConnectionGeneration(..) | Request::ConnectionGenerations(_)
                            | Request::ConnectionDecisions(_)
                        )
                    ) {
                        refresh_deadline = false;
                    }
                    match request {
                        Some(request) if self.stopping.load(Ordering::Acquire)
                            && !matches!(&request, Request::Shutdown(_)) => request.reject(stopped()),
                        Some(Request::MaintenanceChanged(reply)) => {
                            let result = self.maintenance_changed();
                            let _ = reply.send(result);
                        }
                        Some(Request::PresenceChanged(reply)) => {
                            let result = self.presence_changed().await;
                            if let Err(error) = &result { self.record_error(error); }
                            let _ = reply.send(result);
                        }
                        Some(Request::Playing(playing, reply)) => {
                            // Protect an existing human wait, not a new dialogue
                            // that Play must admit before its first question.
                            let human_waiting = self.active.values().any(|active| {
                                matches!(active.kind, ActiveKind::PromptUserToCompleteTask | ActiveKind::AskUser)
                            });
                            let result = self.play(playing).await;
                            if let Err(error) = &result
                                && (!playing || self.pending_completions.is_empty())
                            {
                                self.record_error(error);
                            }
                            if result.is_ok() && self.workflow_run.is_none() && !human_waiting {
                                self.executor.set_dispatch_paused(self.project_id, !playing);
                            }
                            self.publish();
                            let _ = reply.send(result.map(|()| self.state_snapshot()));
                        }
                        Some(Request::Parallelism(input, reply)) => {
                            let result = self.control_parallelism(input);
                            let _ = reply.send(result);
                        }
                        Some(Request::Create(input, herdr, reply)) => { let result = self.create(input, herdr).await; let _ = reply.send(result); }
                        Some(Request::Duplicate(id, reply)) => { let result = self.duplicate(id).await; let _ = reply.send(result); }
                        Some(Request::Reorder(input, reply)) => {
                            let result = store::reorder_in(&self.database, self.project_id, input).map_err(Into::into);
                            if result.is_ok() {
                                if let Err(error) = self.launch() { self.record_error(&error); }
                            }
                            let _ = reply.send(result);
                        }
                        Some(Request::Update(id, input, herdr, reply)) => { let result = self.update(id, input, herdr).await; let _ = reply.send(result); }
                        Some(Request::GenerateList(input, herdr, reply)) => {
                            match self.prepare_list(input, herdr).await {
                                Ok(input) => {
                                    self.executor.set_dispatch_paused(self.project_id, false);
                                    let (cancellation, receiver) = watch::channel(false);
                                    let model = input.model.clone();
                                    let handle = tokio::spawn(self.executor.generate_list(input, self.project_id, Cancellation(receiver)));
                                    self.list_active = Some(ActiveList { model, cancellation, handle: Some(handle), reply: Some(reply) });
                                }
                                Err(error) => { let _ = reply.send(Err(error)); }
                            }
                        }
                        Some(Request::Status(id, status, reply)) => {
                            let result = self.set_status(id, status).await;
                            let _ = reply.send(result);
                        }
                        Some(Request::AnswerQuestion(id, answer, reply)) => {
                            let result = self.answer_question(id, answer).await;
                            let _ = reply.send(result);
                        }
                        Some(Request::Delete(id, reply)) => {
                            let result = self.delete_task(id).await;
                            let _ = reply.send(result);
                        }
                        Some(Request::CleanupCompleted(reply)) => {
                            let _ = reply.send(self.cleanup_completed().await);
                        }
                        Some(Request::AssignContextSpace(id, input, reply)) => {
                            let result = self.change_context(id, input.context_space_id, true).await;
                            let _ = reply.send(result);
                        }
                        Some(Request::UnassignContextSpace(id, context_space_id, reply)) => {
                            let result = self.change_context(id, context_space_id, false).await;
                            let _ = reply.send(result);
                        }
                        Some(Request::ManagedAgents(reply)) => { let _ = reply.send(store::list_managed_agents_in(&self.database, self.project_id).map_err(Into::into)); }
                        Some(Request::ManagedAgent(id, reply)) => { let _ = reply.send(store::get_managed_agent_in(&self.database, self.project_id, id).map_err(Into::into)); }
                        Some(Request::CreateManagedAgent(input, herdr, reply)) => { let result = self.create_managed_agent(input, herdr).await; let _ = reply.send(result); }
                        Some(Request::UpdateManagedAgent(id, input, reply)) => { let result = self.update_managed_agent(id, input).await; let _ = reply.send(result); }
                        Some(Request::ControlManagedAgent(id, input, reply)) => { let result = self.control_managed_agent(id, input); let _ = reply.send(result); }
                        Some(Request::DeleteManagedAgent(id, reply)) => { let result = self.delete_managed_agent(id).await; let _ = reply.send(result); }
                        Some(Request::DeleteOwnedRuntime(slot, runtime, reply)) => { let result = self.delete_owned_runtime(slot, runtime).await; let _ = reply.send(result); }
                        Some(Request::Workflows(reply)) => { let _ = reply.send(workflow::list_in(&self.database, self.project_id).map_err(Into::into)); }
                        Some(Request::Workflow(id, reply)) => { let _ = reply.send(workflow::get_in(&self.database, self.project_id, id, None).map_err(Into::into)); }
                        Some(Request::CreateWorkflow(definition, reply)) => { let _ = reply.send(workflow::create_in(&self.database, self.project_id, definition).map_err(Into::into)); }
                        Some(Request::ReviseWorkflow(id, input, reply)) => { let _ = reply.send(workflow::revise_in(&self.database, self.project_id, id, input).map_err(Into::into)); }
                        Some(Request::DeleteWorkflow(id, reply)) => { let _ = reply.send(workflow::delete_in(&self.database, self.project_id, id).map_err(Into::into)); }
                        Some(Request::StartWorkflow(id, input, reply)) => {
                            let result = self.require_admission().and_then(|()| self.workflow_exclusive(None)).and_then(|()| workflow::start_in(&self.database, self.project_id, id, input).map_err(Into::into));
                            let _ = reply.send(result);
                        }
                        Some(Request::WorkflowRuns(reply)) => { let _ = reply.send(workflow::list_runs_in(&self.database, self.project_id).map_err(Into::into)); }
                        Some(Request::WorkflowRun(id, reply)) => { let _ = reply.send(workflow::get_run_in(&self.database, self.project_id, id).map_err(Into::into)); }
                        Some(Request::ControlWorkflow(id, control, reply)) => { let result = self.control_workflow(id, control).await; let _ = reply.send(result); }
                        Some(Request::CompleteWorkflow(id, completion, reply)) => {
                            let result = async {
                                let question = questions::for_source(&self.database, &QuestionSource::Manual { run_id: id, attempt_id: completion.attempt_id })?;
                                self.answer_question(question.id, QuestionAnswer::Manual { output: completion.output, error: completion.error }).await?;
                                Ok(workflow::get_run_in(&self.database, self.project_id, id)?)
                            }.await;
                            let _ = reply.send(result);
                        }
                        Some(Request::Connections(reply)) => { let _ = reply.send(routing::list_in(&self.database, self.project_id).map_err(Into::into)); }
                        Some(Request::Connection(id,reply)) => { let _ = reply.send(routing::get_in(&self.database, self.project_id, id).map_err(Into::into)); }
                        Some(Request::SaveConnection(id,input,reply)) => { let result = self.save_connection(id, input).await; let _ = reply.send(result); }
                        Some(Request::DeleteConnection(id,reply)) => {
                            let result = routing::delete_in(&self.database, self.project_id, id).map_err(Into::into);
                            if result.is_ok() {
                                if let Err(error) = self.launch() { self.record_error(&error); }
                            }
                            let _ = reply.send(result);
                        }
                        Some(Request::GenerateConnection(input,reply)) => { let result=self.start_generation(input); let _=reply.send(result); }
                        Some(Request::ConnectionGeneration(id,reply)) => { let _=reply.send(routing::generation_in(&self.database, self.project_id, id).map_err(Into::into)); }
                        Some(Request::ConnectionGenerations(reply)) => { let _=reply.send(routing::generations_in(&self.database, self.project_id).map_err(Into::into)); }
                        Some(Request::CancelConnectionGeneration(id,reply)) => { let result=self.cancel_generation(id); let _=reply.send(result); }
                        Some(Request::ConnectionDecisions(reply)) => { let _=reply.send(routing::decisions_in(&self.database, self.project_id).map_err(Into::into)); }
                        Some(Request::ResolveConnectionDecision(id,choice,reply)) => {
                            let result = async {
                                let question = questions::for_source(&self.database, &QuestionSource::Routing { decision_id: id })?;
                                self.answer_question(question.id, QuestionAnswer::Routing { choice }).await?;
                                Ok(routing::decision_in(&self.database, self.project_id, id)?)
                            }.await;
                            let _=reply.send(result);
                        }
                        Some(Request::ControlConnectionDecision(id,control,reply)) => { let result=self.control_decision(id,control); let _=reply.send(result); }
                        Some(Request::Shutdown(reply)) => {
                            self.shutdown_requests(reply, &mut receiver).await;
                            break;
                        }
                        None => { let _ = self.shutdown().await; break; }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ExecutionState, Patch, Status, TaskConfig, TaskKind};
    use std::time::Duration;
    use tempfile::tempdir;
    use tokio::sync::{Mutex, Notify};

    struct NativeOwnershipTripwire;

    impl TaskExecutor for NativeOwnershipTripwire {
        fn ready(&self) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn provision(&self, _task: Task) -> CloseFuture {
            panic!("observed native prompts must not provision managed agents")
        }
        fn release(&self, _task: Task) -> CloseFuture {
            panic!("observed native prompts must not release native agents")
        }
        fn execute(&self, _task: Task, _cancellation: Cancellation) -> ExecutionFuture {
            panic!("observed native prompts must not execute")
        }
        fn cancel(&self, _task: Task) -> CloseFuture {
            panic!("observed native prompts must not cancel native agents")
        }
        fn close(&self) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn native_observations_allow_local_deletion_without_agent_side_effects() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("native-ownership.sqlite3");
        store::test_initialize(&database).unwrap();
        store::upsert_native_observations(
            &database,
            crate::types::DEFAULT_PROJECT_ID,
            &[store::test_native_observation(
                &database,
                crate::types::DEFAULT_PROJECT_ID,
                "session",
                "prompt",
                true,
            )],
        )
        .unwrap();
        let before = store::list(&database).unwrap();
        let native = &before[0];
        let runner = QueueRunner::new(
            database.clone(),
            Arc::new(NativeOwnershipTripwire),
            UsageGuard::disabled(),
        );
        runner.set_playing(true).await.unwrap();
        assert!(runner.state().await.active_task_ids.is_empty());
        assert!(runner.set_status(native.id, Status::Doing).await.is_err());
        assert!(runner.set_status(native.id, Status::Todo).await.is_err());
        assert!(
            runner
                .update(
                    native.id,
                    serde_json::from_str(r#"{"title":"Edited"}"#).unwrap(),
                    Herdr::new(directory.path().to_owned())
                )
                .await
                .is_err()
        );
        assert!(
            runner
                .assign_context_space(
                    native.id,
                    AssignContextSpace {
                        context_space_id: Uuid::new_v4()
                    }
                )
                .await
                .is_err()
        );
        assert!(
            runner
                .unassign_context_space(native.id, Uuid::new_v4())
                .await
                .is_err()
        );
        assert_eq!(store::list(&database).unwrap(), before);
        runner.delete(native.id).await.unwrap();
        assert!(runner.state().await.playing);
        assert!(runner.state().await.active_task_ids.is_empty());
        runner.shutdown().await.unwrap();
        assert!(store::list(&database).unwrap().is_empty());
        store::delete_project(&database, crate::types::DEFAULT_PROJECT_ID).unwrap();
        assert!(store::projects(&database).unwrap().0.is_empty());
    }

    struct ExistingAgentObserver {
        available: std::sync::atomic::AtomicBool,
        provisioned: std::sync::Mutex<Vec<Uuid>>,
    }

    impl TaskExecutor for ExistingAgentObserver {
        fn ready(&self) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn provision(&self, task: Task) -> CloseFuture {
            self.provisioned.lock().unwrap().push(task.id);
            let available = self.available.load(std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                if available {
                    Ok(())
                } else {
                    Err("Native agent unavailable".into())
                }
            })
        }
        fn execute(&self, _task: Task, _cancellation: Cancellation) -> ExecutionFuture {
            panic!("Reconciliation must not execute a task while paused or quota-held")
        }
        fn cancel(&self, _task: Task) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn close(&self) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn persisted_agent_tasks_are_provisioned_at_startup_without_execution() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("existing-agents.sqlite3");
        store::test_initialize(&database).unwrap();
        let first = store::create(&database, input("Existing first")).unwrap();
        store::create(&database, input("Same owned slot")).unwrap();
        let mut completed_input = input("Completed history");
        completed_input.model = Some("provider/completed".into());
        let completed = store::create(&database, completed_input).unwrap();
        store::set_status(&database, completed.id, Status::Done).unwrap();
        let mut human = input("Human-only");
        human.task_kind = TaskKind::PromptUserToCompleteTask;
        human.model = None;
        store::create(&database, human).unwrap();
        let before = store::snapshot_in(&database, first.project_id).unwrap();
        let executor = Arc::new(ExistingAgentObserver {
            available: std::sync::atomic::AtomicBool::new(true),
            provisioned: std::sync::Mutex::new(Vec::new()),
        });
        let (_usage, receiver) = watch::channel(crate::usage::UsageStatus {
            paused: true,
            ..Default::default()
        });
        let runner = QueueRunner::new(
            database.clone(),
            executor.clone(),
            UsageGuard::from_receiver(receiver),
        );
        let state = runner.set_playing(false).await.unwrap();
        assert!(!state.playing && state.usage.paused && state.active_task_ids.is_empty());
        assert!(state.error.is_none());
        assert_eq!(*executor.provisioned.lock().unwrap(), vec![first.id]);
        assert_eq!(
            store::snapshot_in(&database, first.project_id).unwrap(),
            before
        );
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn persisted_agent_failure_is_visible_and_play_repairs_it_during_quota_hold() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("existing-agent-retry.sqlite3");
        store::test_initialize(&database).unwrap();
        let task = store::create(&database, input("Existing task")).unwrap();
        let executor = Arc::new(ExistingAgentObserver {
            available: std::sync::atomic::AtomicBool::new(false),
            provisioned: std::sync::Mutex::new(Vec::new()),
        });
        let (_usage, receiver) = watch::channel(crate::usage::UsageStatus {
            paused: true,
            ..Default::default()
        });
        let runner = QueueRunner::new(
            database.clone(),
            executor.clone(),
            UsageGuard::from_receiver(receiver),
        );
        let failed = runner.set_playing(false).await.unwrap();
        assert!(!failed.playing && failed.usage.paused);
        assert!(
            failed
                .error
                .as_deref()
                .is_some_and(|error| error.contains("Native agent unavailable"))
        );
        executor
            .available
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let repaired = runner.set_playing(true).await.unwrap();
        assert!(repaired.playing && repaired.usage.paused);
        assert!(repaired.error.is_none() && repaired.active_task_ids.is_empty());
        assert_eq!(
            *executor.provisioned.lock().unwrap(),
            vec![task.id, task.id]
        );
        assert_eq!(store::get(&database, task.id).unwrap(), task);
        runner.shutdown().await.unwrap();
    }

    struct ProvisionObserver {
        database: PathBuf,
        events: Arc<Mutex<Vec<(String, Task)>>>,
    }

    impl TaskExecutor for ProvisionObserver {
        fn ready(&self) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn provision(&self, task: Task) -> CloseFuture {
            let database = self.database.clone();
            let events = self.events.clone();
            Box::pin(async move {
                // New task publication is strictly after successful provisioning.
                if task.title != "Edited" {
                    assert!(matches!(
                        store::get_in(&database, task.project_id, task.id),
                        Err(store::StoreError::NotFound)
                    ));
                }
                let reject = task.model.as_deref() == Some("provider/rejected");
                events.lock().await.push(("provision".into(), task));
                if reject {
                    Err("Model unavailable".into())
                } else {
                    Ok(())
                }
            })
        }
        fn release(&self, task: Task) -> CloseFuture {
            let events = self.events.clone();
            Box::pin(async move {
                events.lock().await.push(("release".into(), task));
                Ok(())
            })
        }
        fn execute(&self, _task: Task, _cancellation: Cancellation) -> ExecutionFuture {
            panic!("Creating an agent must not execute a prompt")
        }
        fn cancel(&self, _task: Task) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn close(&self) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
    }

    fn native_replay_input(source: Uuid, target: Uuid) -> SaveBody {
        serde_json::from_value(serde_json::json!({
            "expected_revision": null, "generation_id": null, "approve_code": false,
            "replay_native_tasks": true,
            "configuration": {
                "source": { "kind": "task", "task_id": source },
                "kind": "human", "description": "Choose the replay destination",
                "model": null, "human_message_mode": "written",
                "options": [{
                    "id": Uuid::new_v4(), "target": { "kind": "task", "task_id": target },
                    "label": "Replay saved prompt"
                }]
            }
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn native_duplicate_and_replay_route_execute_managed_copies_only_after_play() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("native-replay-execution.sqlite3");
        let project = crate::types::DEFAULT_PROJECT_ID;
        store::test_initialize(&database).unwrap();
        store::upsert_native_observations(
            &database,
            project,
            &[
                store::test_native_observation(&database, project, "session", "source", true),
                store::test_native_observation(&database, project, "session", "target", true),
            ],
        )
        .unwrap();
        let originals = store::list(&database).unwrap();
        let (executor, mut attempts) = observed_executor();
        let runner = QueueRunner::new(database.clone(), executor, UsageGuard::disabled());
        let duplicate = runner.duplicate(originals[0].id).await.unwrap();
        assert_eq!(duplicate.description, originals[0].description);
        assert_eq!(duplicate.model, originals[0].model);
        let saved = runner
            .save_connection(None, native_replay_input(duplicate.id, originals[1].id))
            .await
            .unwrap();
        let routing::BoardRef::Task {
            task_id: replay_target,
        } = saved.configuration.options[0].target
        else {
            panic!("expected a replay task")
        };
        assert_ne!(replay_target, originals[1].id);
        assert!(!runner.state().await.playing);
        assert!(attempts.try_recv().is_err());
        runner.set_playing(true).await.unwrap();
        let (id, completed) = next_attempt(&mut attempts).await;
        assert_eq!(id, duplicate.id);
        completed.send(()).unwrap();
        let decision = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(decision) = routing::decisions(&database).unwrap().pop()
                    && questions::for_source(
                        &database,
                        &QuestionSource::Routing {
                            decision_id: decision.id,
                        },
                    )
                    .is_ok()
                {
                    break decision;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        runner
            .resolve_connection_decision(decision.id, saved.configuration.options[0].id.to_string())
            .await
            .unwrap();
        let (id, completed) = next_attempt(&mut attempts).await;
        assert_eq!(id, replay_target);
        completed.send(()).unwrap();
        wait_queue(&runner, |state| state.active_task_ids.is_empty()).await;
        for original in &originals {
            assert_eq!(store::get(&database, original.id).unwrap(), *original);
        }
        assert_eq!(
            store::get(&database, replay_target).unwrap().status,
            Status::Done
        );
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn replay_provision_and_save_failures_compensate_every_new_owned_task() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("native-replay-rollback.sqlite3");
        let project = crate::types::DEFAULT_PROJECT_ID;
        store::test_initialize(&database).unwrap();
        let source = store::test_native_observation(&database, project, "session", "source", true);
        let mut target =
            store::test_native_observation(&database, project, "session", "target", true);
        target.model = Some("provider/rejected".into());
        store::upsert_native_observations(&database, project, &[source.clone(), target.clone()])
            .unwrap();
        let originals = store::list(&database).unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let runner = QueueRunner::new(
            database.clone(),
            Arc::new(ProvisionObserver {
                database: database.clone(),
                events: events.clone(),
            }),
            UsageGuard::disabled(),
        );
        let input = native_replay_input(originals[0].id, originals[1].id);
        let before = store::snapshot_in(&database, project).unwrap();
        let mut without_consent = input.clone();
        without_consent.replay_native_tasks = false;
        assert!(runner.save_connection(None, without_consent).await.is_err());
        assert!(events.lock().await.is_empty());
        assert_eq!(store::snapshot_in(&database, project).unwrap(), before);
        assert!(runner.save_connection(None, input.clone()).await.is_err());
        assert_eq!(store::snapshot_in(&database, project).unwrap(), before);
        assert!(routing::list(&database).unwrap().is_empty());
        let failed = std::mem::take(&mut *events.lock().await);
        let provisioned: Vec<_> = failed
            .iter()
            .filter(|(event, _)| event == "provision")
            .map(|(_, task)| task.id)
            .collect();
        let released: Vec<_> = failed
            .iter()
            .filter(|(event, _)| event == "release")
            .map(|(_, task)| task.id)
            .collect();
        assert_eq!(provisioned.len(), 2);
        assert_eq!(released, provisioned.into_iter().rev().collect::<Vec<_>>());
        assert!(failed.iter().all(|(_, task)| task.native_source.is_none()));

        target.model = Some("provider/available".into());
        store::upsert_native_observations(&database, project, &[source, target]).unwrap();
        let before = store::snapshot_in(&database, project).unwrap();
        rusqlite::Connection::open(&database).unwrap().execute_batch(
            "CREATE TRIGGER reject_replay_connection BEFORE INSERT ON connection_revisions BEGIN SELECT RAISE(ABORT,'injected save failure'); END;"
        ).unwrap();
        assert!(runner.save_connection(None, input).await.is_err());
        assert_eq!(store::snapshot_in(&database, project).unwrap(), before);
        assert!(routing::list(&database).unwrap().is_empty());
        let failed = events.lock().await;
        let provisioned: Vec<_> = failed
            .iter()
            .filter(|(event, _)| event == "provision")
            .map(|(_, task)| task.id)
            .collect();
        let released: Vec<_> = failed
            .iter()
            .filter(|(event, _)| event == "release")
            .map(|(_, task)| task.id)
            .collect();
        assert_eq!(provisioned.len(), 2);
        assert_eq!(released, provisioned.into_iter().rev().collect::<Vec<_>>());
        assert!(failed.iter().all(|(_, task)| task.native_source.is_none()));
        drop(failed);
        assert!(!runner.state().await.playing);
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn creation_and_duplication_provision_before_publication_without_execution() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("provision.sqlite3");
        store::test_initialize(&database).unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let runner = QueueRunner::new(
            database.clone(),
            Arc::new(ProvisionObserver {
                database: database.clone(),
                events: events.clone(),
            }),
            UsageGuard::disabled(),
        );
        let herdr = Herdr::new(directory.path().to_owned());
        let mut missing = input("Missing selection");
        missing.model = None;
        assert!(matches!(
            runner.create(missing, herdr.clone()).await,
            Err(QueueError::Store(store::StoreError::Validation(_)))
        ));
        assert!(events.lock().await.is_empty());
        assert!(store::list(&database).unwrap().is_empty());
        let mut selected = input("Selected");
        selected.model = Some("provider/selected".into());
        let first = runner.create(selected, herdr.clone()).await.unwrap();
        let mut inherited_input = input("Inherited");
        inherited_input.model = None;
        let inherited = runner.create(inherited_input, herdr.clone()).await.unwrap();
        let copied = runner.duplicate(first.id).await.unwrap();
        assert_eq!(inherited.model, first.model);
        assert_eq!(copied.agent_slot(), first.agent_slot());
        assert_eq!(events.lock().await.len(), 3);
        assert_eq!(
            store::snapshot_in(&database, first.project_id)
                .unwrap()
                .default_model,
            first.model
        );
        let before = store::snapshot_in(&database, first.project_id).unwrap();
        let mut rejected = input("Rejected");
        rejected.model = Some("provider/rejected".into());
        assert!(runner.create(rejected, herdr).await.is_err());
        assert_eq!(
            store::snapshot_in(&database, first.project_id).unwrap(),
            before
        );
        assert_eq!(events.lock().await.last().unwrap().0, "release");
        runner.delete(first.id).await.unwrap();
        assert_eq!(events.lock().await.last().unwrap().1.id, first.id);
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn invalid_prerequisite_authoring_never_changes_provisioned_ownership() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("prerequisite-provision.sqlite3");
        store::test_initialize(&database).unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let runner = QueueRunner::new(
            database.clone(),
            Arc::new(ProvisionObserver {
                database: database.clone(),
                events: events.clone(),
            }),
            UsageGuard::disabled(),
        );
        let herdr = Herdr::new(directory.path().to_owned());
        let first = runner
            .create(input("Existing owner"), herdr.clone())
            .await
            .unwrap();
        let mut dependent = input("Dependent");
        dependent.prerequisite_ids = vec![first.id];
        let dependent = runner.create(dependent, herdr.clone()).await.unwrap();
        let before = store::list(&database).unwrap();
        events.lock().await.clear();

        let mut unknown = input("Must not provision");
        unknown.model = Some("provider/new".into());
        unknown.prerequisite_ids = vec![Uuid::new_v4()];
        assert!(matches!(
            runner.create(unknown, herdr.clone()).await,
            Err(QueueError::Store(store::StoreError::Validation(_)))
        ));
        assert!(matches!(
            runner
                .update(
                    first.id,
                    serde_json::from_value(serde_json::json!({
                        "title":"Edited",
                        "model":"provider/replacement",
                        "prerequisite_ids":[dependent.id],
                    }))
                    .unwrap(),
                    herdr,
                )
                .await,
            Err(QueueError::Store(store::StoreError::Validation(_)))
        ));
        assert!(
            events.lock().await.is_empty(),
            "invalid authoring must not provision or release"
        );
        assert_eq!(store::list(&database).unwrap(), before);
        runner.shutdown().await.unwrap();
    }

    async fn resolve_human_fixture(
        database: &std::path::Path,
        queue: &QueueRunner,
        task: Uuid,
        answer: QuestionAnswer,
    ) -> Result<Task, QueueError> {
        let question = questions::list(database)?.questions.into_iter().find(|q| matches!(q.source, QuestionSource::PromptUserToCompleteTask { task_id, .. } if task_id == task))
            .ok_or_else(|| WorkflowError::Conflict("No active human question".into()))?;
        queue.answer_question(question.id, answer).await?;
        Ok(store::get_in(database, question.project_id.unwrap(), task)?)
    }

    struct Controlled {
        release: Arc<Notify>,
        stopped: Arc<Notify>,
    }
    impl TaskExecutor for Controlled {
        fn ready(&self) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn execute(&self, _task: Task, mut cancellation: Cancellation) -> ExecutionFuture {
            let release = self.release.clone();
            let stopped = self.stopped.clone();
            Box::pin(async move {
                tokio::select! { _ = release.notified() => ExecutionResult::success("done"), _ = cancellation.cancelled() => {
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    stopped.notify_one();
                    ExecutionResult::failure("cancelled")
                } }
            })
        }
        fn execute_dialog(&self, _task: Task, mut cancellation: Cancellation) -> ExecutionFuture {
            Box::pin(async move {
                cancellation.cancelled().await;
                ExecutionResult::failure("cancelled")
            })
        }
        fn cancel_dialog(&self, _task: Task) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn cancel(&self, _task: Task) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn close(&self) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
    }

    struct DialogAnswerer {
        release: Arc<Notify>,
    }
    impl TaskExecutor for DialogAnswerer {
        fn ready(&self) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn execute(&self, _task: Task, mut cancellation: Cancellation) -> ExecutionFuture {
            let release = self.release.clone();
            Box::pin(async move {
                tokio::select! {
                    _ = release.notified() => ExecutionResult::success("Decision recorded."),
                    _ = cancellation.cancelled() => ExecutionResult::retry("cancelled"),
                }
            })
        }
        fn execute_dialog(&self, _task: Task, mut cancellation: Cancellation) -> ExecutionFuture {
            let release = self.release.clone();
            Box::pin(async move {
                tokio::select! {
                    _ = release.notified() => ExecutionResult::success("Decision recorded."),
                    _ = cancellation.cancelled() => ExecutionResult::retry("cancelled"),
                }
            })
        }
        fn ask_user_prompt(&self, _task: Uuid) -> Option<AskUserPrompt> {
            Some(AskUserPrompt {
                prompt_id: "call-1".into(),
                intent: "Choose".into(),
                questions: vec![crate::types::AskUserQuestion {
                    id: "choice".into(),
                    question: "Which option?".into(),
                    options: vec![],
                    multi: false,
                }],
            })
        }
        fn cancel(&self, _task: Task) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn close(&self) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
    }
    fn input(title: &str) -> CreateTask {
        CreateTask {
            trigger_mode: Default::default(),
            agent_id: None,
            title: title.into(),
            description: None,
            images: Vec::new(),
            prerequisite_ids: Vec::new(),
            model: Some("provider/model".into()),
            space_id: None,
            space_name: None,
            task_kind: TaskKind::Standard,
            task_config: None,
        }
    }

    type Attempt = (Uuid, oneshot::Sender<()>);

    struct ObservedExecutor {
        attempts: mpsc::UnboundedSender<Attempt>,
        cleanup: Arc<Mutex<Option<oneshot::Receiver<Result<(), String>>>>>,
        cleanup_started: Arc<Notify>,
        unavailable: std::sync::atomic::AtomicBool,
        cancellations: std::sync::atomic::AtomicUsize,
        closes: std::sync::atomic::AtomicUsize,
        missing_root: std::sync::Mutex<Option<(Uuid, u64)>>,
    }

    impl TaskExecutor for ObservedExecutor {
        fn reconcile_managed_agent(&self, agent: ManagedAgent) -> RosterFuture {
            let observation = *self.missing_root.lock().unwrap();
            Box::pin(async move { Ok(observation.filter(|(owner, _)| *owner == agent.id).map(|(_, rev)| rev)) })
        }
        fn force_release_slot(&self, _project: Uuid, _slot: String, _runtime: Uuid) -> CloseFuture {
            self.ready()
        }
        fn provision_managed_agent(&self, _agent: ManagedAgent) -> CloseFuture {
            self.ready()
        }
        fn release_managed_agent(&self, _project: Uuid, _owner: Uuid) -> CloseFuture {
            self.ready()
        }
        fn ready(&self) -> CloseFuture {
            let unavailable = self.unavailable.load(std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                if unavailable {
                    Err("executor unavailable".into())
                } else {
                    Ok(())
                }
            })
        }
        fn execute(&self, task: Task, mut cancellation: Cancellation) -> ExecutionFuture {
            let (release, released) = oneshot::channel();
            let attempts = self.attempts.clone();
            Box::pin(async move {
                attempts.send((task.id, release)).unwrap();
                tokio::select! {
                    _ = released => ExecutionResult::success("completed"),
                    // A successful result racing cancellation must not advance the queue.
                    _ = cancellation.cancelled() => ExecutionResult::success("racing completion"),
                }
            })
        }
        fn execute_dialog(&self, task: Task, cancellation: Cancellation) -> ExecutionFuture {
            self.execute(task, cancellation)
        }
        fn generate_list(
            &self,
            request: CreateTaskList,
            project_id: Uuid,
            mut cancellation: Cancellation,
        ) -> ExecutionFuture {
            let (release, released) = oneshot::channel();
            self.attempts.send((project_id, release)).unwrap();
            Box::pin(async move {
                tokio::select! {
                    _ = released => ExecutionResult::success("generated")
                        .with_generated_tasks(vec![input(&request.title)]),
                    _ = cancellation.cancelled() => ExecutionResult::failure("cancelled"),
                }
            })
        }
        fn cancel(&self, _task: Task) -> CloseFuture {
            self.cancellations
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let cleanup = self.cleanup.clone();
            let started = self.cleanup_started.clone();
            Box::pin(async move {
                let cleanup = cleanup.lock().await.take();
                started.notify_one();
                match cleanup {
                    Some(cleanup) => cleanup.await.unwrap(),
                    None => Ok(()),
                }
            })
        }
        fn cancel_dialog(&self, task: Task) -> CloseFuture {
            self.cancel(task)
        }
        fn close(&self) -> CloseFuture {
            self.closes.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
        fn close_project(&self, _project: Uuid) -> CloseFuture {
            let cleanup = self.cleanup.clone();
            let started = self.cleanup_started.clone();
            Box::pin(async move {
                let cleanup = cleanup.lock().await.take();
                match cleanup {
                    Some(cleanup) => {
                        started.notify_one();
                        cleanup.await.unwrap()
                    }
                    None => Ok(()),
                }
            })
        }
    }

    #[tokio::test]
    async fn deleting_active_shared_owner_conflicts_but_pending_neighbor_does_not_cancel() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("shared-delete.sqlite3");
        store::test_initialize(&database).unwrap();
        let mut selected = input("Active");
        selected.model = Some("provider/model".into());
        let first = store::create(&database, selected.clone()).unwrap();
        selected.title = "Pending neighbor".into();
        let second = store::create(&database, selected).unwrap();
        let (executor, mut attempts) = observed_executor();
        let runner = QueueRunner::new(database.clone(), executor.clone(), UsageGuard::disabled());
        runner.set_status(first.id, Status::Doing).await.unwrap();
        let (_, _completion) = next_attempt(&mut attempts).await;
        assert!(matches!(
            runner.delete(first.id).await,
            Err(QueueError::Store(store::StoreError::RunningConflict))
        ));
        runner.delete(second.id).await.unwrap();
        assert_eq!(runner.state().await.active_task_ids, vec![first.id]);
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        runner.delete(first.id).await.unwrap();
        assert!(store::list(&database).unwrap().is_empty());
        runner.shutdown().await.unwrap();
    }

    enum OwnerRemoval { Requested, RuntimeExit, MissingRoot }

    #[tokio::test]
    async fn deleting_active_named_owner_admits_unrelated_successor_without_play() {
        active_named_owner_deletion(OwnerRemoval::Requested).await;
    }

    #[tokio::test]
    async fn witnessed_native_exit_drains_active_owner_without_replay_or_pausing_peers() {
        active_named_owner_deletion(OwnerRemoval::RuntimeExit).await;
    }

    #[tokio::test]
    async fn play_retires_unenrolled_owner_during_active_work_without_pausing_peers() {
        active_named_owner_deletion(OwnerRemoval::MissingRoot).await;
    }

    async fn active_named_owner_deletion(mode: OwnerRemoval) {
        let directory = tempdir().unwrap();
        let database = directory.path().join("delete-owner-admission.sqlite3");
        store::test_initialize(&database).unwrap();
        let owners: Vec<_> = ["First", "Second"]
            .into_iter()
            .map(|name| {
                store::create_managed_agent_in(
                    &database,
                    crate::types::DEFAULT_PROJECT_ID,
                    CreateManagedAgent {
                        name: name.into(),
                        model: "provider/model".into(),
                        color: "#89b4fa".into(),
                    },
                )
                .unwrap()
            })
            .collect();
        let tasks: Vec<_> = owners
            .iter()
            .map(|owner| {
                store::create(
                    &database,
                    serde_json::from_value(serde_json::json!({
                        "title": owner.name, "agent_id": owner.id,
                    }))
                    .unwrap(),
                )
                .unwrap()
            })
            .collect();
        let (executor, mut attempts) = observed_executor();
        let runner = QueueRunner::new(database.clone(), executor.clone(), UsageGuard::disabled());
        runner.set_playing(true).await.unwrap();
        let (id, _cancelled_completion) = next_attempt(&mut attempts).await;
        assert_eq!(id, tasks[0].id);
        match mode {
            OwnerRemoval::Requested => runner.delete_managed_agent(owners[0].id).await.unwrap(),
            OwnerRemoval::RuntimeExit => {
                rusqlite::Connection::open(&database).unwrap().execute(
                    "INSERT INTO pending_native_exits(project_id,slot_key,runtime_id) VALUES(?1,?2,?3)",
                    rusqlite::params![owners[0].project_id.to_string(),tasks[0].agent_slot(),Uuid::new_v4().to_string()],
                ).unwrap();
                runner.set_playing(true).await.unwrap();
            }
            OwnerRemoval::MissingRoot => {
                rusqlite::Connection::open(&database).unwrap().execute(
                    "UPDATE managed_agents SET provision_pending=0 WHERE id=?1", [owners[0].id.to_string()],
                ).unwrap();
                let revision = crate::project_binding::require_ready(&database, owners[0].project_id)
                    .unwrap().workspace_binding.revision;
                *executor.missing_root.lock().unwrap() = Some((owners[0].id, revision));
                runner.set_playing(true).await.unwrap();
            }
        }
        assert!(store::pending_native_exits(&database, owners[0].project_id).unwrap().is_empty());
        let (id, completion) = next_attempt(&mut attempts).await;
        assert_eq!(id, tasks[1].id);
        assert!(runner.state().await.playing);
        let deleted_task = store::get(&database, tasks[0].id).unwrap();
        assert_eq!(deleted_task.execution_state, ExecutionState::Failed);
        assert_eq!(deleted_task.agent_id, Some(owners[0].id));
        assert_eq!(
            store::list_managed_agents_in(&database, owners[0].project_id)
                .unwrap()
                .agents,
            vec![owners[1].clone()]
        );
        completion.send(()).unwrap();
        wait_queue(&runner, |state| state.active_task_ids.is_empty()).await;
        assert_eq!(
            store::get(&database, tasks[1].id).unwrap().status,
            Status::Done
        );
        assert!(attempts.try_recv().is_err());
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn native_exit_of_isolated_slot_preserves_its_named_owner_and_sibling() {
        let dir = tempdir().unwrap();
        let database = dir.path().join("isolated-exit.sqlite3");
        store::test_initialize(&database).unwrap();
        let project = crate::types::DEFAULT_PROJECT_ID;
        let owner = store::create_managed_agent_in(&database, project, CreateManagedAgent {
            name: "Shared owner".into(), model: "provider/model".into(), color: "#123abc".into(),
        }).unwrap();
        let mut request = input("Isolated");
        request.agent_id = Some(owner.id);
        let task = store::create(&database, request.clone()).unwrap();
        request.title = "Same owner, different slot".into();
        let sibling = store::create(&database, request).unwrap();
        let context = store::create_context_space(&database, crate::types::CreateContextSpace {
            name: "Task context".into(),
            file_path: dir.path().join("context.txt").to_string_lossy().into_owned(),
            text: Some("Task-local text".into()),
        }).unwrap();
        let isolated = store::assign_context_space_in(&database, project, task.id,
            AssignContextSpace { context_space_id: context.id }).unwrap();
        assert_ne!(isolated.agent_slot(), sibling.agent_slot());
        let (executor, mut attempts) = observed_executor();
        let runner = QueueRunner::new(database.clone(), executor, UsageGuard::disabled());
        runner.set_playing(true).await.unwrap();
        let (active, _cancelled) = next_attempt(&mut attempts).await;
        assert_eq!(active, isolated.id);
        runner.delete_owned_runtime(isolated.agent_slot(), Uuid::new_v4()).await.unwrap();
        let (active, completed) = next_attempt(&mut attempts).await;
        assert_eq!(active, sibling.id);
        assert_eq!(store::get_managed_agent_in(&database, project, owner.id).unwrap(), owner);
        assert!(store::native_runtime_task_deleted_in(&database, project, isolated.id).unwrap());
        assert!(!store::native_runtime_task_deleted_in(&database, project, sibling.id).unwrap());
        completed.send(()).unwrap();
        wait_queue(&runner, |state| state.active_task_ids.is_empty()).await;
        runner.set_playing(true).await.unwrap();
        assert!(attempts.try_recv().is_err(), "Play recreated the closed isolated slot");
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn running_named_assignment_cannot_retarget_or_change_its_model() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("named-retarget.sqlite3");
        store::test_initialize(&database).unwrap();
        let first = store::create_managed_agent_in(
            &database,
            crate::types::DEFAULT_PROJECT_ID,
            serde_json::from_value(serde_json::json!({
                "name":"First", "model":"provider/model", "color":"#123abc",
            }))
            .unwrap(),
        )
        .unwrap();
        let second = store::create_managed_agent_in(
            &database,
            first.project_id,
            serde_json::from_value(serde_json::json!({
                "name":"Second", "model":"provider/model", "color":"#abcdef",
            }))
            .unwrap(),
        )
        .unwrap();
        let task = store::create(
            &database,
            serde_json::from_value(serde_json::json!({"title":"Active", "agent_id":first.id}))
                .unwrap(),
        )
        .unwrap();
        let (executor, mut attempts) = observed_executor();
        let runner = QueueRunner::new(database.clone(), executor.clone(), UsageGuard::disabled());
        runner.set_status(task.id, Status::Doing).await.unwrap();
        let (_, _completion) = next_attempt(&mut attempts).await;
        for update in [
            serde_json::json!({"title":"Active","agent_id":second.id}),
            serde_json::json!({"title":"Active","agent_id":null}),
            serde_json::json!({"title":"Active","model":"provider/other"}),
        ] {
            assert!(matches!(
                runner
                    .update(
                        task.id,
                        serde_json::from_value(update).unwrap(),
                        Herdr::new(directory.path().to_owned()),
                    )
                    .await,
                Err(QueueError::Store(store::StoreError::RunningConflict))
            ));
        }
        let retained = store::get(&database, task.id).unwrap();
        assert_eq!(retained.agent_id, Some(first.id));
        assert_eq!(retained.model, Some(first.model));
        assert_eq!(runner.state().await.active_task_ids, vec![task.id]);
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn paused_fifo_owner_retains_retry_and_manual_start_cannot_preempt() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("named-admission.sqlite3");
        store::test_initialize(&database).unwrap();
        let owner = |name| {
            store::create_managed_agent_in(
                &database,
                crate::types::DEFAULT_PROJECT_ID,
                serde_json::from_value(serde_json::json!({
                    "name": name, "model": "provider/model", "color": "#123abc",
                }))
                .unwrap(),
            )
            .unwrap()
        };
        let first = owner("First");
        let second = owner("Second");
        let task = |title, agent| {
            store::create(
                &database,
                serde_json::from_value(serde_json::json!({"title": title, "agent_id": agent}))
                    .unwrap(),
            )
            .unwrap()
        };
        let head = task("Failed head", first.id);
        let tail = task("Waiting neighbor", second.id);
        let claimed = store::claim_task(&database, false).unwrap().unwrap();
        store::finish_execution(
            &database,
            head.id,
            claimed.execution_attempt.unwrap(),
            false,
            "",
            Some("previous failure"),
            &[],
            false,
        )
        .unwrap();
        store::control_managed_agent_in(
            &database,
            first.project_id,
            first.id,
            ControlManagedAgent { playing: false },
        )
        .unwrap();
        let (executor, mut attempts) = observed_executor();
        let queue = QueueRunner::new(database.clone(), executor.clone(), UsageGuard::disabled());
        let state = queue.set_playing(true).await.unwrap();
        assert!(state.playing && state.active_task_ids.is_empty());
        assert!(attempts.try_recv().is_err());
        assert_eq!(
            store::get(&database, head.id).unwrap().execution_state,
            ExecutionState::Failed
        );
        assert_eq!(store::get(&database, tail.id).unwrap().status, Status::Todo);
        // An unrelated control must neither bypass the paused FIFO head nor consume
        // the explicit retry requested by project Play.
        queue
            .control_managed_agent(second.id, ControlManagedAgent { playing: true })
            .await
            .unwrap();
        assert!(attempts.try_recv().is_err());
        queue
            .control_managed_agent(first.id, ControlManagedAgent { playing: true })
            .await
            .unwrap();
        let (id, release) = next_attempt(&mut attempts).await;
        assert_eq!(id, head.id);
        let active = store::get(&database, head.id).unwrap();
        assert_ne!(active.execution_attempt, claimed.execution_attempt);
        queue
            .control_managed_agent(second.id, ControlManagedAgent { playing: false })
            .await
            .unwrap();
        assert!(matches!(
            queue.set_status(tail.id, Status::Doing).await,
            Err(QueueError::Store(store::StoreError::ManagedAgentConflict(
                _
            ))),
        ));
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert_eq!(
            store::get(&database, head.id).unwrap().execution_attempt,
            active.execution_attempt
        );
        assert_eq!(queue.state().await.active_task_ids, vec![head.id]);
        release.send(()).unwrap();
        wait_queue(&queue, |state| state.active_task_ids.is_empty()).await;
        assert!(queue.state().await.playing);
        assert!(attempts.try_recv().is_err());
        // Agent Play while the project is paused changes only named intent.
        queue.set_playing(false).await.unwrap();
        queue
            .control_managed_agent(second.id, ControlManagedAgent { playing: true })
            .await
            .unwrap();
        assert!(!queue.state().await.playing);
        assert!(attempts.try_recv().is_err());
        queue.set_playing(true).await.unwrap();
        let (id, release) = next_attempt(&mut attempts).await;
        assert_eq!(id, tail.id);
        release.send(()).unwrap();
        wait_queue(&queue, |state| state.active_task_ids.is_empty()).await;
        assert_eq!(store::get(&database, tail.id).unwrap().status, Status::Done);
        queue.shutdown().await.unwrap();
    }

    fn observed_executor() -> (Arc<ObservedExecutor>, mpsc::UnboundedReceiver<Attempt>) {
        let (attempts, receiver) = mpsc::unbounded_channel();
        (
            Arc::new(ObservedExecutor {
                attempts,
                cleanup: Arc::new(Mutex::new(None)),
                cleanup_started: Arc::new(Notify::new()),
                unavailable: std::sync::atomic::AtomicBool::new(false),
                cancellations: std::sync::atomic::AtomicUsize::new(0),
                closes: Default::default(),
                missing_root: Default::default(),
            }),
            receiver,
        )
    }

    async fn next_attempt(attempts: &mut mpsc::UnboundedReceiver<Attempt>) -> Attempt {
        tokio::time::timeout(Duration::from_secs(2), attempts.recv())
            .await
            .unwrap()
            .unwrap()
    }

    async fn wait_queue(runner: &QueueRunner, predicate: impl Fn(&QueueState) -> bool) {
        let mut state = runner.state.clone();
        tokio::time::timeout(Duration::from_secs(2), state.wait_for(predicate))
            .await
            .unwrap()
            .unwrap();
    }

    fn independent_task(database: &std::path::Path, title: &str, owner: &str) -> Task {
        let mut task = input(title);
        task.model = Some(format!("provider/{owner}"));
        store::create(database, task).unwrap()
    }

    #[tokio::test]
    async fn live_parallelism_increase_fills_and_decrease_drains_without_restarting() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("live-cap.sqlite3");
        store::test_initialize(&database).unwrap();
        let first = independent_task(&database, "First", "a");
        let same = independent_task(&database, "Same owner", "a");
        let peer = independent_task(&database, "Peer", "b");
        let third = independent_task(&database, "Third", "c");
        let overflow = independent_task(&database, "Overflow", "d");
        let (executor, mut attempts) = observed_executor();
        let runner = QueueRunner::new(database.clone(), executor.clone(), UsageGuard::disabled());
        runner.set_playing(true).await.unwrap();
        let (id, first_release) = next_attempt(&mut attempts).await;
        assert_eq!(id, first.id);
        let first_before = store::get(&database, first.id).unwrap();
        runner
            .control_parallelism(ProjectParallelism {
                max_parallel_tasks: 3,
            })
            .await
            .unwrap();
        let mut releases = HashMap::from([(first.id, first_release)]);
        for _ in 0..2 {
            let (id, release) = next_attempt(&mut attempts).await;
            releases.insert(id, release);
        }
        assert_eq!(
            runner.state().await.active_task_ids,
            vec![first.id, peer.id, third.id]
        );
        assert_eq!(store::get(&database, first.id).unwrap(), first_before);
        assert_eq!(
            store::get(&database, same.id).unwrap().execution_state,
            ExecutionState::Idle
        );
        let retained = store::get(&database, peer.id).unwrap();
        runner
            .control_parallelism(ProjectParallelism {
                max_parallel_tasks: 1,
            })
            .await
            .unwrap();
        assert_eq!(
            runner.state().await.active_task_ids,
            vec![first.id, peer.id, third.id]
        );
        assert_eq!(store::get(&database, peer.id).unwrap(), retained);
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        releases.remove(&first.id).unwrap().send(()).unwrap();
        wait_queue(&runner, |state| {
            state.active_task_ids == vec![peer.id, third.id]
        })
        .await;
        assert!(attempts.try_recv().is_err());
        releases.remove(&peer.id).unwrap().send(()).unwrap();
        wait_queue(&runner, |state| state.active_task_ids == vec![third.id]).await;
        assert!(attempts.try_recv().is_err());
        assert_eq!(
            store::get(&database, overflow.id).unwrap().execution_state,
            ExecutionState::Idle
        );
        runner.set_playing(false).await.unwrap();
        runner
            .control_parallelism(ProjectParallelism {
                max_parallel_tasks: 4,
            })
            .await
            .unwrap();
        assert!(!runner.state().await.playing);
        assert!(attempts.try_recv().is_err());
        releases.remove(&third.id).unwrap().send(()).unwrap();
        wait_queue(&runner, |state| state.active_task_ids.is_empty()).await;
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn parallel_cancel_keeps_peer_attempt_and_same_owner_serial() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("parallel-cancel.sqlite3");
        store::test_initialize(&database).unwrap();
        let first = independent_task(&database, "First", "owner-a");
        let same = independent_task(&database, "Same owner", "owner-a");
        let peer = independent_task(&database, "Peer", "owner-b");
        let extra = independent_task(&database, "Capacity overflow", "owner-c");
        let (executor, mut attempts) = observed_executor();
        let runner = QueueRunner::new(database.clone(), executor.clone(), UsageGuard::disabled());
        runner
            .control_parallelism(ProjectParallelism {
                max_parallel_tasks: 2,
            })
            .await
            .unwrap();
        runner.set_playing(true).await.unwrap();
        let mut releases = HashMap::new();
        for _ in 0..2 {
            let (id, release) = next_attempt(&mut attempts).await;
            releases.insert(id, release);
        }
        assert_eq!(
            runner.state().await.active_task_ids,
            vec![first.id, peer.id]
        );
        assert!(releases.contains_key(&first.id) && releases.contains_key(&peer.id));
        assert!(attempts.try_recv().is_err());
        runner
            .control_parallelism(ProjectParallelism {
                max_parallel_tasks: 1,
            })
            .await
            .unwrap();
        assert_eq!(
            runner.state().await.active_task_ids,
            vec![first.id, peer.id]
        );
        let retained = store::get(&database, peer.id).unwrap();
        runner.set_status(first.id, Status::Todo).await.unwrap();
        assert_eq!(runner.state().await.active_task_ids, vec![peer.id]);
        assert_eq!(store::get(&database, peer.id).unwrap(), retained);
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        releases.remove(&peer.id).unwrap().send(()).unwrap();
        wait_queue(&runner, |state| state.active_task_ids.is_empty()).await;
        assert_eq!(
            store::get(&database, peer.id).unwrap().execution_state,
            ExecutionState::Succeeded
        );
        assert_eq!(
            store::get(&database, first.id).unwrap().status,
            Status::Todo
        );
        assert_eq!(
            store::get(&database, same.id).unwrap().execution_state,
            ExecutionState::Idle
        );
        assert_eq!(
            store::get(&database, extra.id).unwrap().execution_state,
            ExecutionState::Idle
        );
        assert!(attempts.try_recv().is_err());
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn parallel_manual_start_preempts_only_conflicting_owner() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("parallel-preemption.sqlite3");
        store::test_initialize(&database).unwrap();
        let first = independent_task(&database, "First", "owner-a");
        let peer = independent_task(&database, "Peer", "owner-b");
        let replacement = independent_task(&database, "Replacement", "owner-a");
        let overflow = independent_task(&database, "Overflow", "owner-c");
        let (executor, mut attempts) = observed_executor();
        let runner = QueueRunner::new(database.clone(), executor.clone(), UsageGuard::disabled());
        runner
            .control_parallelism(ProjectParallelism {
                max_parallel_tasks: 2,
            })
            .await
            .unwrap();
        runner.set_playing(true).await.unwrap();
        let mut releases = HashMap::new();
        for _ in 0..2 {
            let (id, release) = next_attempt(&mut attempts).await;
            releases.insert(id, release);
        }
        let before = store::list(&database).unwrap();
        assert!(runner.set_status(overflow.id, Status::Doing).await.is_err());
        assert_eq!(store::list(&database).unwrap(), before);
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        let retained = store::get(&database, peer.id).unwrap();
        runner
            .set_status(replacement.id, Status::Doing)
            .await
            .unwrap();
        let (id, replacement_release) = next_attempt(&mut attempts).await;
        assert_eq!(id, replacement.id);
        assert_eq!(
            runner.state().await.active_task_ids,
            vec![peer.id, replacement.id]
        );
        let peer_after = store::get(&database, peer.id).unwrap();
        assert_eq!(peer_after.execution_state, retained.execution_state);
        assert_eq!(peer_after.execution_output, retained.execution_output);
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(
            store::get(&database, first.id).unwrap().status,
            Status::Todo
        );
        runner.set_playing(false).await.unwrap();
        releases.remove(&peer.id).unwrap().send(()).unwrap();
        replacement_release.send(()).unwrap();
        wait_queue(&runner, |state| state.active_task_ids.is_empty()).await;
        assert_eq!(store::get(&database, peer.id).unwrap().status, Status::Done);
        assert_eq!(
            store::get(&database, replacement.id).unwrap().status,
            Status::Done
        );
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn parallel_shutdown_drains_every_owner_and_restart_stays_paused() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("parallel-restart.sqlite3");
        store::test_initialize(&database).unwrap();
        let first = independent_task(&database, "First", "owner-a");
        let peer = independent_task(&database, "Peer", "owner-b");
        let (executor, mut attempts) = observed_executor();
        let runner = QueueRunner::new(database.clone(), executor.clone(), UsageGuard::disabled());
        runner
            .control_parallelism(ProjectParallelism {
                max_parallel_tasks: 2,
            })
            .await
            .unwrap();
        runner.set_playing(true).await.unwrap();
        let first_release = next_attempt(&mut attempts).await;
        let peer_release = next_attempt(&mut attempts).await;
        runner.shutdown().await.unwrap();
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            2
        );
        assert!(runner.state().await.active_task_ids.is_empty());
        for id in [first.id, peer.id] {
            assert_eq!(
                store::get(&database, id).unwrap().execution_state,
                ExecutionState::Failed
            );
        }
        drop((first_release, peer_release));
        let reopened = QueueRunner::new(database.clone(), executor, UsageGuard::disabled());
        let state = reopened.set_playing(false).await.unwrap();
        assert!(!state.playing && state.active_task_ids.is_empty());
        assert!(attempts.try_recv().is_err());
        reopened.set_playing(true).await.unwrap();
        let mut resumed = HashMap::new();
        for _ in 0..2 {
            let (id, release) = next_attempt(&mut attempts).await;
            resumed.insert(id, release);
        }
        assert_eq!(
            reopened.state().await.active_task_ids,
            vec![first.id, peer.id]
        );
        assert!(resumed.contains_key(&first.id) && resumed.contains_key(&peer.id));
        for release in resumed.into_values() {
            release.send(()).unwrap();
        }
        wait_queue(&reopened, |state| state.active_task_ids.is_empty()).await;
        for id in [first.id, peer.id] {
            assert_eq!(
                store::get(&database, id).unwrap().execution_state,
                ExecutionState::Succeeded
            );
        }
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn parallel_shutdown_retains_uncertain_owner_while_draining_peers() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("parallel-uncertain-close.sqlite3");
        store::test_initialize(&database).unwrap();
        let first = independent_task(&database, "Uncertain owner", "owner-a");
        let peer = independent_task(&database, "Confirmed peer", "owner-b");
        let (executor, mut attempts) = observed_executor();
        let runner = QueueRunner::new(database.clone(), executor.clone(), UsageGuard::disabled());
        runner
            .control_parallelism(ProjectParallelism {
                max_parallel_tasks: 2,
            })
            .await
            .unwrap();
        runner.set_playing(true).await.unwrap();
        let first_release = next_attempt(&mut attempts).await;
        let peer_release = next_attempt(&mut attempts).await;
        let (cleanup, cleaned) = oneshot::channel();
        *executor.cleanup.lock().await = Some(cleaned);
        cleanup
            .send(Err("individual cleanup is unconfirmed".into()))
            .unwrap();
        assert!(matches!(
            runner.shutdown().await,
            Err(QueueError::Unavailable(_))
        ));
        assert_eq!(runner.state().await.active_task_ids, vec![first.id]);
        assert_eq!(
            store::get(&database, first.id).unwrap().execution_state,
            ExecutionState::Running
        );
        assert_eq!(
            store::get(&database, peer.id).unwrap().execution_state,
            ExecutionState::Failed
        );
        assert!(runner.set_playing(true).await.is_err());
        runner.shutdown().await.unwrap();
        assert!(runner.state().await.active_task_ids.is_empty());
        assert_eq!(
            store::get(&database, first.id).unwrap().execution_state,
            ExecutionState::Failed
        );
        drop((first_release, peer_release));
    }

    #[tokio::test]
    async fn cleanup_completed_leaves_playing_parallel_owners_and_shared_runtime_intact() {
        let directory = tempdir().unwrap();
        let db = directory.path().join("clean-playing.sqlite3");
        store::test_initialize(&db).unwrap();
        let done = independent_task(&db, "Done", "owner-a");
        store::set_status(&db, done.id, Status::Done).unwrap();
        let mut first = input("Active on same slot");
        first.model = done.model.clone();
        first.prerequisite_ids = vec![done.id];
        let first = store::create(&db, first).unwrap();
        let peer = independent_task(&db, "Active peer", "owner-b");
        let (executor, mut attempts) = observed_executor();
        let runner = QueueRunner::new(db.clone(), executor.clone(), UsageGuard::disabled());
        runner.control_parallelism(ProjectParallelism { max_parallel_tasks: 2 }).await.unwrap();
        runner.set_playing(true).await.unwrap();
        let turns = [next_attempt(&mut attempts).await, next_attempt(&mut attempts).await];
        let runtime = Uuid::new_v4();
        let ledger = rusqlite::Connection::open(&db).unwrap();
        ledger.execute("INSERT INTO project_managed_runtimes(project_id,slot_key,runtime_id,evidence,processes) VALUES(?1,?2,?3,?4,'[]')",
            rusqlite::params![done.project_id.to_string(),done.agent_slot(),runtime.to_string(),
                serde_json::json!({"workspace":done.space_id}).to_string()]).unwrap();
        let before = runner.state().await;
        assert!(before.playing);
        assert_eq!(before.active_task_ids, [first.id, peer.id]);
        let mut retained = store::get(&db, first.id).unwrap();
        assert_eq!(retained.execution_state, ExecutionState::Running);
        assert_eq!(retained.prerequisite_ids, [done.id]);
        retained.prerequisite_ids.clear();
        assert_eq!(runner.cleanup_completed().await.unwrap().deleted_ids, [done.id]);
        assert_eq!(store::get(&db, first.id).unwrap(), retained);
        assert_eq!(runner.state().await, before);
        assert!(attempts.try_recv().is_err());
        assert_eq!(executor.cancellations.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(ledger.query_row("SELECT EXISTS(SELECT 1 FROM project_managed_runtimes WHERE runtime_id=?1)",
            [runtime.to_string()], |row| row.get::<_, bool>(0)).unwrap());
        for (_, finish) in turns {
            finish.send(()).unwrap();
        }
        wait_queue(&runner, |state| state.active_task_ids.is_empty()).await;
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn parallel_delete_last_reference_preserves_live_peer() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("parallel-delete.sqlite3");
        store::test_initialize(&database).unwrap();
        let first = independent_task(&database, "Delete this owner", "owner-a");
        let peer = independent_task(&database, "Keep this owner", "owner-b");
        let (executor, mut attempts) = observed_executor();
        let runner = QueueRunner::new(database.clone(), executor, UsageGuard::disabled());
        runner
            .control_parallelism(ProjectParallelism {
                max_parallel_tasks: 2,
            })
            .await
            .unwrap();
        runner.set_playing(true).await.unwrap();
        let mut releases = HashMap::new();
        for _ in 0..2 {
            let (id, release) = next_attempt(&mut attempts).await;
            releases.insert(id, release);
        }
        let before = store::get(&database, peer.id).unwrap();
        runner.delete(first.id).await.unwrap();
        assert!(matches!(
            store::get(&database, first.id),
            Err(store::StoreError::NotFound)
        ));
        assert_eq!(store::get(&database, peer.id).unwrap(), before);
        assert_eq!(runner.state().await.active_task_ids, vec![peer.id]);
        releases.remove(&peer.id).unwrap().send(()).unwrap();
        wait_queue(&runner, |state| state.active_task_ids.is_empty()).await;
        assert_eq!(
            store::get(&database, peer.id).unwrap().execution_state,
            ExecutionState::Succeeded
        );
        runner.shutdown().await.unwrap();
    }

    fn judge_route(database: &std::path::Path, source: Uuid, target: Uuid) -> Connection {
        routing::save(
            database,
            None,
            SaveBody {
                expected_revision: None,
                configuration: Configuration {
                    composition: None,
                    source: routing::BoardRef::Task { task_id: source },
                    kind: routing::Kind::LlmJudge,
                    description: "Choose the next task".into(),
                    model: Some("provider/model".into()),
                    space_id: Some("workspace".into()),
                    human_message_mode: routing::HumanMessageMode::Written,
                    normal_label: None,
                    options: vec![routing::Choice {
                        id: Uuid::new_v4(),
                        target: routing::BoardRef::Task { task_id: target },
                        label: "Target".into(),
                        condition: Some("The target is appropriate".into()),
                    }],
                    max_traversals: 1,
                    timeout_seconds: 30,
                    code: None,
                },
                generation_id: None,
                approve_code: false,
                replay_native_tasks: false,
            },
        )
        .unwrap()
    }

    #[tokio::test]
    async fn task_deletion_drains_only_matching_routing_and_preserves_other_project_execution() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("delete-routing-cleanup.sqlite3");
        store::test_initialize(&database).unwrap();
        let source = store::create(&database, input("Source")).unwrap();
        let mut target = input("Target");
        target.prerequisite_ids = vec![source.id];
        let target = store::create(&database, target).unwrap();
        let unrelated = store::create(&database, input("Unrelated")).unwrap();
        let connection = judge_route(&database, source.id, target.id);
        let other = store::test_create_project(&database, "Other".into()).unwrap();
        let foreign = store::create_in(&database, other.id, input("Foreign work")).unwrap();
        let (executor, mut attempts) = observed_executor();
        let queues = ProjectQueues::new(database.clone(), executor.clone(), UsageGuard::disabled());
        let runner = queues.for_project(source.project_id).unwrap();
        let independent = queues.for_project(other.id).unwrap();
        independent.set_playing(true).await.unwrap();
        let (id, _foreign_completion) = next_attempt(&mut attempts).await;
        assert_eq!(id, foreign.id);
        runner.set_playing(true).await.unwrap();
        let (id, source_completion) = next_attempt(&mut attempts).await;
        assert_eq!(id, source.id);
        source_completion.send(()).unwrap();
        let (decision_id, _routing_completion) = next_attempt(&mut attempts).await;
        let decision = routing::decision(&database, decision_id).unwrap();
        assert_eq!(decision.connection_id, connection.id);
        executor.cleanup_started.notified().await;

        let cancellations = executor
            .cancellations
            .load(std::sync::atomic::Ordering::SeqCst);
        let playback = runner.state().await.playing;
        let blocked = runner.cleanup_completed().await.unwrap_err();
        assert!(blocked.to_string().contains(&decision_id.to_string()));
        assert_eq!(runner.state().await.playing, playback);
        assert_eq!(store::get(&database, source.id).unwrap().status, Status::Done);
        runner.delete(unrelated.id).await.unwrap();
        assert_eq!(
            routing::decision(&database, decision_id).unwrap().status,
            "evaluating"
        );
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            cancellations
        );
        let foreign_before = store::get_in(&database, other.id, foreign.id).unwrap();
        let (cleanup, cleaned) = oneshot::channel();
        *executor.cleanup.lock().await = Some(cleaned);
        let (reply, mut deleted) = oneshot::channel();
        runner
            .requests
            .send(Request::Delete(source.id, reply))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), executor.cleanup_started.notified())
            .await
            .unwrap();
        assert!(matches!(
            deleted.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(
            store::get(&database, source.id).unwrap().status,
            Status::Done
        );
        assert_eq!(
            routing::decision(&database, decision_id).unwrap().status,
            "cancelled"
        );
        assert_eq!(store::get(&database, target.id).unwrap().prerequisite_ids, [source.id]);
        assert_eq!(independent.state().await.active_task_ids, vec![foreign.id]);
        assert!(independent.state().await.playing);
        assert_eq!(
            store::get_in(&database, other.id, foreign.id).unwrap(),
            foreign_before
        );
        cleanup.send(Ok(())).unwrap();
        tokio::time::timeout(Duration::from_secs(2), deleted)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(matches!(
            store::get(&database, source.id),
            Err(store::StoreError::NotFound)
        ));
        let retained_target = store::get(&database, target.id).unwrap();
        assert_eq!(retained_target.status, Status::Todo);
        assert!(retained_target.prerequisite_ids.is_empty());
        assert!(!runner.state().await.playing);
        let cancelled = routing::decision(&database, decision_id).unwrap();
        assert_eq!(cancelled.status, "cancelled");
        assert!(cancelled.choice.is_none());
        assert_eq!(
            routing::get(&database, connection.id).unwrap().traversals,
            0
        );
        assert!(attempts.try_recv().is_err());
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn task_deletion_rejects_incomplete_cleanup_even_after_routing_receipt_is_cancelled() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("delete-routing-fence.sqlite3");
        store::test_initialize(&database).unwrap();
        let source = store::create(&database, input("Source")).unwrap();
        let target = store::create(&database, input("Target")).unwrap();
        judge_route(&database, source.id, target.id);
        let (executor, mut attempts) = observed_executor();
        let runner = QueueRunner::new(database.clone(), executor.clone(), UsageGuard::disabled());
        runner.set_playing(true).await.unwrap();
        let (_, source_completion) = next_attempt(&mut attempts).await;
        source_completion.send(()).unwrap();
        let (decision_id, _routing_completion) = next_attempt(&mut attempts).await;
        executor.cleanup_started.notified().await;
        let (cleanup, cleaned) = oneshot::channel();
        *executor.cleanup.lock().await = Some(cleaned);
        let (reply, deleted) = oneshot::channel();
        runner
            .requests
            .send(Request::Delete(target.id, reply))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), executor.cleanup_started.notified())
            .await
            .unwrap();
        cleanup
            .send(Err("cleanup ownership uncertain".into()))
            .unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), deleted)
                .await
                .unwrap()
                .unwrap(),
            Err(QueueError::Unavailable(_))
        ));
        // The cancelled receipt is terminal, but its retained worker ownership is not.
        assert!(matches!(
            runner.delete(target.id).await,
            Err(QueueError::Unavailable(_))
        ));
        assert!(matches!(
            runner.delete(source.id).await,
            Err(QueueError::Unavailable(_))
        ));
        assert_eq!(
            store::get(&database, target.id).unwrap().status,
            Status::Todo
        );
        assert_eq!(
            store::get(&database, source.id).unwrap().status,
            Status::Done
        );
        let cancelled = routing::decision(&database, decision_id).unwrap();
        assert_eq!(cancelled.status, "cancelled");
        assert!(cancelled.choice.is_none());
        assert_eq!(
            routing::get(&database, cancelled.connection_id)
                .unwrap()
                .traversals,
            0
        );
        assert!(!runner.state().await.playing);
        assert!(runner.set_playing(true).await.is_err());
        assert!(attempts.try_recv().is_err());
        assert!(runner.shutdown().await.is_err());
    }

    #[tokio::test]
    async fn removal_cancels_paused_local_routing_before_releasing_ownership() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("routing-removal.sqlite3");
        store::test_initialize(&database).unwrap();
        let (executor, mut attempts) = observed_executor();
        let queues = ProjectQueues::new(database.clone(), executor, UsageGuard::disabled());
        let project_id = crate::types::DEFAULT_PROJECT_ID;
        let queue = queues.for_project(project_id).unwrap();
        let source = store::create(&database, input("Routing source")).unwrap();
        let target = store::create(&database, input("Routing target")).unwrap();
        let code = directory.path().join("route.py");
        let started = directory.path().join("routing-started");
        std::fs::write(
            &code,
            format!(
                "# trackr-returns: [true,false]\nimport os,time\n\
             def choose(context):\n    open({:?}, 'w').write(os.getcwd())\n    \
             while True:\n        time.sleep(0.01)\n",
                started.to_string_lossy(),
            ),
        )
        .unwrap();
        let choice = Uuid::new_v4();
        queue
            .save_connection(
                None,
                SaveBody {
                    expected_revision: None,
                    configuration: Configuration {
                        composition: None,
                        source: routing::BoardRef::Task { task_id: source.id },
                        kind: routing::Kind::LinkedCode,
                        description: "Hold the old local routing process".into(),
                        model: None,
                        space_id: None,
                        human_message_mode: routing::HumanMessageMode::Written,
                        normal_label: None,
                        options: vec![routing::Choice {
                            id: choice,
                            target: routing::BoardRef::Task { task_id: target.id },
                            label: "Target".into(),
                            condition: None,
                        }],
                        max_traversals: 1,
                        timeout_seconds: 30,
                        code: Some(routing::CodeConfiguration {
                            language: "python".into(),
                            entrypoint: "choose".into(),
                            directory: None,
                            file: Some(routing::FileRef {
                                path: code.to_string_lossy().into_owned(),
                                sha256: String::new(),
                            }),
                            repair_from: None,
                            returns: vec![serde_json::json!(true), serde_json::json!(false)],
                            mappings: vec![
                                routing::ReturnMapping {
                                    value: serde_json::json!(true),
                                    choice: choice.to_string(),
                                },
                                routing::ReturnMapping {
                                    value: serde_json::json!(false),
                                    choice: "normal".into(),
                                },
                            ],
                        }),
                    },
                    generation_id: None,
                    approve_code: true,
                    replay_native_tasks: false,
                },
            )
            .await
            .unwrap();
        queue.set_playing(true).await.unwrap();
        let (task, release) = next_attempt(&mut attempts).await;
        assert_eq!(task, source.id);
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        queue.set_playing(false).await.unwrap();
        assert!(queue.state().await.active_task_ids.is_empty());
        assert_eq!(
            std::fs::read_to_string(&started).unwrap(),
            directory.path().to_string_lossy()
        );
        let decision = queue.connection_decisions().await.unwrap().pop().unwrap();
        assert_eq!(decision.status, "evaluating");
        tokio::time::timeout(Duration::from_secs(5), queues.remove_project(project_id))
            .await
            .unwrap()
            .unwrap();
        let decision = routing::decision_in(&database, project_id, decision.id).unwrap();
        assert_ne!(decision.status, "evaluating");
        assert!(matches!(
            queues.for_project(project_id),
            Err(QueueError::Unavailable(_))
        ));
        assert_eq!(
            store::get(&database, target.id).unwrap().status,
            Status::Todo
        );
        assert!(attempts.try_recv().is_err());
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn removal_cleanup_failure_retains_worker_and_serializes_queued_dispatch() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("failed-removal.sqlite3");
        store::test_initialize(&database).unwrap();
        let (executor, mut attempts) = observed_executor();
        let queues = ProjectQueues::new(database.clone(), executor.clone(), UsageGuard::disabled());
        let project_id = crate::types::DEFAULT_PROJECT_ID;
        let queue = queues.for_project(project_id).unwrap();
        let task = store::create(&database, input("After cleanup")).unwrap();
        let (finish_cleanup, cleanup) = oneshot::channel();
        *executor.cleanup.lock().await = Some(cleanup);
        let removal = {
            let queues = queues.clone();
            tokio::spawn(async move { queues.remove_project(project_id).await })
        };
        tokio::time::timeout(Duration::from_secs(2), executor.cleanup_started.notified())
            .await
            .unwrap();
        let (reply, mut response) = oneshot::channel();
        queues
            .for_project(project_id)
            .unwrap()
            .requests
            .send(Request::Playing(true, reply))
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut response)
                .await
                .is_err()
        );
        assert!(attempts.try_recv().is_err());
        finish_cleanup
            .send(Err("retained runtime identity is uncertain".into()))
            .unwrap();
        assert!(matches!(
            removal.await.unwrap(),
            Err(QueueError::Unavailable(_))
        ));
        assert!(matches!(
            response.await.unwrap(),
            Err(QueueError::Unavailable(_))
        ));
        assert!(!queue.state().await.playing);
        assert!(queue.state().await.error.is_some());
        queues.reconcile_project(project_id).unwrap();
        assert!(matches!(
            queue.set_playing(true).await,
            Err(QueueError::Unavailable(_))
        ));
        assert_eq!(store::get(&database, task.id).unwrap().status, Status::Todo);
        assert!(attempts.try_recv().is_err());
        queues.remove_project(project_id).await.unwrap();
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(matches!(
            queues.for_project(project_id),
            Err(QueueError::Unavailable(_))
        ));
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cleanly_closed_queue_reopens_only_when_ready_without_replaying_effects() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("closed-recovery.sqlite3");
        store::test_initialize(&database).unwrap();
        let task = store::create(&database, input("Retained pending task")).unwrap();
        let before = store::snapshot_in(&database, task.project_id).unwrap();
        let executor = Arc::new(ExistingAgentObserver {
            available: std::sync::atomic::AtomicBool::new(true),
            provisioned: std::sync::Mutex::new(Vec::new()),
        });
        let queues = ProjectQueues::new(database.clone(), executor.clone(), UsageGuard::disabled());
        let old = queues.for_project(task.project_id).unwrap();
        old.set_playing(false).await.unwrap();
        assert_eq!(*executor.provisioned.lock().unwrap(), vec![task.id]);
        queues.remove_project(task.project_id).await.unwrap();
        assert!(matches!(
            queues.for_project(task.project_id),
            Err(QueueError::Unavailable(_))
        ));

        // Restart initialization disconnects the binding, not its history.
        store::initialize(&database).unwrap();
        assert!(queues.reconcile_project(task.project_id).is_err());
        assert!(matches!(
            queues.for_project(task.project_id),
            Err(QueueError::Unavailable(_))
        ));
        crate::project_binding::test_authorize(&database, task.project_id).unwrap();
        queues.reconcile_project(task.project_id).unwrap();
        let recovered = queues.for_project(task.project_id).unwrap();
        assert!(!recovered.set_playing(false).await.unwrap().playing);
        assert!(recovered.state().await.active_task_ids.is_empty());
        assert!(matches!(
            old.set_playing(true).await,
            Err(QueueError::Unavailable(_))
        ));
        queues.reconcile_project(task.project_id).unwrap();
        assert!(
            !queues
                .for_project(task.project_id)
                .unwrap()
                .set_playing(false)
                .await
                .unwrap()
                .playing
        );
        assert_eq!(*executor.provisioned.lock().unwrap(), vec![task.id]);
        assert_eq!(
            store::snapshot_in(&database, task.project_id)
                .unwrap()
                .tasks,
            before.tasks
        );
        assert_eq!(*queues.subscribe_playback().borrow(), 0);
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn startup_recovery_failure_stays_diagnostic_and_is_not_restarted_by_reconcile() {
        for table in ["connection_generations", "workflow_runs"] {
            let directory = tempdir().unwrap();
            let database = directory.path().join("startup-failure.sqlite3");
            store::test_initialize(&database).unwrap();
            let db = rusqlite::Connection::open(&database).unwrap();
            db.execute_batch(&format!(
                "ALTER TABLE {table} RENAME TO unavailable_history"
            ))
            .unwrap();
            let (executor, mut attempts) = observed_executor();
            let queues = ProjectQueues::new(database.clone(), executor, UsageGuard::disabled());
            let id = crate::types::DEFAULT_PROJECT_ID;
            let queue = queues.for_project(id).unwrap();
            tokio::time::timeout(Duration::from_secs(2), queue.requests.closed())
                .await
                .unwrap();
            let diagnostic = queue.state().await.error.unwrap();
            assert_eq!(
                queue.set_playing(true).await.unwrap_err().to_string(),
                diagnostic
            );
            db.execute_batch(&format!(
                "ALTER TABLE unavailable_history RENAME TO {table}"
            ))
            .unwrap();
            assert_eq!(
                queues.reconcile_project(id).unwrap_err().to_string(),
                diagnostic
            );
            assert_eq!(
                queues
                    .for_project(id)
                    .unwrap()
                    .set_playing(true)
                    .await
                    .unwrap_err()
                    .to_string(),
                diagnostic
            );
            assert!(attempts.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn removal_survives_disconnected_caller_without_replacement_dispatch() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("disconnected-removal.sqlite3");
        store::test_initialize(&database).unwrap();
        let task = store::create(&database, input("Owned task")).unwrap();
        let next = store::create(&database, input("Never dispatched")).unwrap();
        let (executor, mut attempts) = observed_executor();
        let queues = ProjectQueues::new(database.clone(), executor.clone(), UsageGuard::disabled());
        let project_id = crate::types::DEFAULT_PROJECT_ID;
        let queue = queues.for_project(project_id).unwrap();
        queue.set_playing(true).await.unwrap();
        let (started, _release) = next_attempt(&mut attempts).await;
        assert_eq!(started, task.id);
        let (finish_cleanup, cleanup) = oneshot::channel();
        *executor.cleanup.lock().await = Some(cleanup);
        let removal = {
            let queues = queues.clone();
            tokio::spawn(async move { queues.remove_project(project_id).await })
        };
        tokio::time::timeout(Duration::from_secs(2), executor.cleanup_started.notified())
            .await
            .unwrap();
        removal.abort();
        assert!(removal.await.unwrap_err().is_cancelled());
        let (reply, mut response) = oneshot::channel();
        queues
            .for_project(project_id)
            .unwrap()
            .requests
            .send(Request::Playing(true, reply))
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut response)
                .await
                .is_err()
        );
        assert!(attempts.try_recv().is_err());
        finish_cleanup.send(Ok(())).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), response)
                .await
                .unwrap()
                .is_err()
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while queues.for_project(project_id).is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // A repeated close is safe, but the old durable project cannot admit a
        // replacement worker while the lifecycle coordinator archives history.
        queues.remove_project(project_id).await.unwrap();
        assert!(matches!(
            queue.set_playing(true).await,
            Err(QueueError::Unavailable(_))
        ));
        assert_eq!(store::get(&database, next.id).unwrap().status, Status::Todo);
        assert!(attempts.try_recv().is_err());
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn imported_doing_requires_binding_then_replays_before_todo_without_touching_source() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("import-playback.sqlite3");
        let saves = directory.path().join("saves");
        store::test_initialize(&database).unwrap();
        let done = store::create(&database, input("Already finished")).unwrap();
        store::set_status(&database, done.id, Status::Done).unwrap();
        let todo = store::create(&database, input("Next")).unwrap();
        let doing = store::create(&database, input("In progress")).unwrap();
        let (usage, receiver) = watch::channel(crate::usage::UsageStatus::default());
        let (executor, mut attempts) = observed_executor();
        let queues = ProjectQueues::new(
            database.clone(),
            executor.clone(),
            UsageGuard::from_receiver(receiver),
        );
        let source = queues
            .for_project(crate::types::DEFAULT_PROJECT_ID)
            .unwrap();
        source.set_status(doing.id, Status::Doing).await.unwrap();
        let (id, source_release) = next_attempt(&mut attempts).await;
        assert_eq!(id, doing.id);
        let source_before = store::list(&database).unwrap();
        let db = rusqlite::Connection::open(&database).unwrap();
        let source_attempt: String = db
            .query_row(
                "SELECT attempt_id FROM connection_task_attempts WHERE task_id=?1",
                [doing.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let saved = crate::project_saves::save(&database, &saves, crate::types::DEFAULT_PROJECT_ID)
            .unwrap();
        let loaded = crate::project_saves::load(&database, &saves, &saved.filename).unwrap();
        let second = crate::project_saves::load(&database, &saves, &saved.filename).unwrap();
        assert_ne!(loaded.project.id, second.project.id);
        let imported = store::list_in(&database, loaded.project.id).unwrap();
        assert_eq!(
            imported
                .iter()
                .map(|task| (&task.title, task.status))
                .collect::<Vec<_>>(),
            source_before
                .iter()
                .map(|task| (&task.title, task.status))
                .collect::<Vec<_>>(),
        );
        assert!(
            imported
                .iter()
                .all(|task| source_before.iter().all(|old| old.id != task.id))
        );
        let replay = imported
            .iter()
            .find(|task| task.title == doing.title)
            .unwrap();
        let successor = imported
            .iter()
            .find(|task| task.title == todo.title)
            .unwrap();
        assert_eq!(replay.execution_state, ExecutionState::Idle);
        assert!(replay.execution_output.is_none() && replay.execution_error.is_none());
        assert!(replay.subtasks.is_empty());
        let imported_attempts: i64 = db.query_row(
            "SELECT COUNT(*) FROM connection_task_attempts a JOIN tasks t ON t.id=a.task_id WHERE t.project_id=?1",
            [loaded.project.id.to_string()], |row| row.get(0),
        ).unwrap();
        assert_eq!(imported_attempts, 0);

        let paused = queues.for_project(loaded.project.id).unwrap();
        // Exercise actor startup and usage wake paths without granting playback intent.
        paused.set_playing(false).await.unwrap();
        usage.send_modify(|status| status.paused = true);
        wait_queue(&paused, |state| state.usage.paused).await;
        usage.send_modify(|status| status.paused = false);
        wait_queue(&paused, |state| !state.usage.paused).await;
        assert!(!paused.state().await.playing);
        assert!(paused.state().await.active_task_ids.is_empty());
        assert!(attempts.try_recv().is_err());
        assert_eq!(
            store::list_in(&database, loaded.project.id).unwrap(),
            imported
        );
        assert_eq!(store::list(&database).unwrap(), source_before);
        assert_eq!(source.state().await.active_task_ids, vec![doing.id]);
        assert!(source.state().await.playing);
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(attempts.try_recv().is_err());

        assert!(paused.set_playing(true).await.is_err());
        assert!(attempts.try_recv().is_err());
        crate::project_binding::test_authorize(&database, loaded.project.id).unwrap();
        paused.set_playing(true).await.unwrap();
        let (id, replay_release) = next_attempt(&mut attempts).await;
        assert_eq!(id, replay.id);
        let replay_attempt: String = db
            .query_row(
                "SELECT attempt_id FROM connection_task_attempts WHERE task_id=?1",
                [replay.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_ne!(replay_attempt, source_attempt);
        replay_release.send(()).unwrap();
        let (id, successor_release) = next_attempt(&mut attempts).await;
        assert_eq!(id, successor.id);
        assert_eq!(store::list(&database).unwrap(), source_before);
        paused.set_playing(false).await.unwrap();
        successor_release.send(()).unwrap();
        wait_queue(&paused, |state| state.active_task_ids.is_empty()).await;
        source.set_playing(false).await.unwrap();
        source_release.send(()).unwrap();
        wait_queue(&source, |state| state.active_task_ids.is_empty()).await;
        assert!(
            store::list_in(&database, loaded.project.id)
                .unwrap()
                .iter()
                .all(|task| task.status == Status::Done)
        );
        assert_eq!(store::get(&database, todo.id).unwrap().status, Status::Todo);
        assert!(attempts.try_recv().is_err());
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn context_assignment_reports_invalid_external_target_and_missing_badge() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("assign.sqlite3");
        store::test_initialize(&database).unwrap();
        let mut dialog = input("External review");
        dialog.task_kind = TaskKind::AskUser;
        dialog.space_id = Some("workspace".into());
        dialog.task_config = Some(TaskConfig::AskUser {
            tab_id: "tab".into(),
            agent_id: "agent".into(),
            agent_name: "Reviewer".into(),
        });
        let task = store::create(&database, dialog).unwrap();
        let context = store::create_context_space(&database, crate::types::CreateContextSpace {
            name: "Review".into(),
            file_path: directory.path().join("context").to_str().unwrap().into(),
            text: Some("disposable".into()),
        }).unwrap();
        let (executor, _) = observed_executor();
        let queue = QueueRunner::new(database.clone(), executor, UsageGuard::disabled());
        let assignment = AssignContextSpace { context_space_id: context.id };
        assert!(matches!(queue.assign_context_space(Uuid::new_v4(), assignment.clone()).await,
            Err(QueueError::Store(store::StoreError::NotFound))));
        assert!(matches!(queue.assign_context_space(task.id, assignment).await,
            Err(QueueError::Store(store::StoreError::Validation(_)))));
        assert!(matches!(queue.unassign_context_space(task.id, context.id).await,
            Err(QueueError::Store(store::StoreError::ContextAssignmentNotFound))));
        assert!(store::get(&database, task.id).unwrap().context_spaces.is_empty());
        queue.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn imported_dialog_requires_explicit_rebinding_without_claiming_or_cancelling_source() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("import-dialog.sqlite3");
        let saves = directory.path().join("saves");
        store::test_initialize(&database).unwrap();
        let mut dialog = input("External approval");
        dialog.task_kind = TaskKind::AskUser;
        dialog.space_id = Some("workspace".into());
        dialog.task_config = Some(TaskConfig::AskUser {
            tab_id: "source-tab".into(),
            agent_id: "source-agent".into(),
            agent_name: "Reviewer".into(),
        });
        let original = store::create(&database, dialog).unwrap();
        let (executor, mut attempts) = observed_executor();
        let queues = ProjectQueues::new(database.clone(), executor.clone(), UsageGuard::disabled());
        let source = queues
            .for_project(crate::types::DEFAULT_PROJECT_ID)
            .unwrap();
        source.set_playing(true).await.unwrap();
        let (id, source_release) = next_attempt(&mut attempts).await;
        assert_eq!(id, original.id);
        let saved = crate::project_saves::save(&database, &saves, crate::types::DEFAULT_PROJECT_ID)
            .unwrap();
        let loaded = crate::project_saves::load(&database, &saves, &saved.filename).unwrap();
        let imported = store::list_in(&database, loaded.project.id)
            .unwrap()
            .remove(0);
        let queue = queues.for_project(loaded.project.id).unwrap();
        assert!(matches!(
            queue.set_playing(true).await,
            Err(QueueError::Store(store::StoreError::ProjectConflict(_)))
        ));
        crate::project_binding::test_authorize(&database, loaded.project.id).unwrap();
        assert!(matches!(
            queue.set_playing(true).await,
            Err(QueueError::Store(store::StoreError::Conflict(_)))
        ));
        assert!(queue.state().await.error.is_some());
        assert!(!queue.state().await.playing);
        assert!(queue.state().await.active_task_ids.is_empty());
        assert_eq!(
            store::get_in(&database, loaded.project.id, imported.id).unwrap(),
            imported
        );
        assert!(
            questions::list(&database)
                .unwrap()
                .questions
                .iter()
                .all(|q| q.project_id != Some(loaded.project.id))
        );

        // Unrelated edits must not authorize the saved external session.
        let mut update: UpdateTask = serde_json::from_value(serde_json::json!({
            "title": "Renamed approval"
        }))
        .unwrap();
        store::update_in(&database, loaded.project.id, imported.id, update.clone()).unwrap();
        assert!(queue.set_status(imported.id, Status::Doing).await.is_err());
        assert!(attempts.try_recv().is_err());
        // A blocked explicit start must not preempt an unrelated owner in this actor either.
        let other =
            store::create_in(&database, loaded.project.id, input("Independent work")).unwrap();
        queue.set_status(other.id, Status::Doing).await.unwrap();
        let (id, other_release) = next_attempt(&mut attempts).await;
        assert_eq!(id, other.id);
        assert!(queue.set_status(imported.id, Status::Doing).await.is_err());
        assert_eq!(queue.state().await.active_task_ids, vec![other.id]);
        assert_eq!(
            store::get_in(&database, loaded.project.id, other.id)
                .unwrap()
                .execution_state,
            ExecutionState::Running
        );
        queue.set_playing(false).await.unwrap();
        other_release.send(()).unwrap();
        wait_queue(&queue, |state| state.active_task_ids.is_empty()).await;
        assert_eq!(source.state().await.active_task_ids, vec![original.id]);
        assert_eq!(
            store::get(&database, original.id).unwrap().execution_state,
            ExecutionState::Running
        );
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );

        // Blocked Todo promotion rolls back, preserving the visible board column.
        queue.set_status(imported.id, Status::Todo).await.unwrap();
        assert!(queue.set_playing(true).await.is_err());
        assert_eq!(
            store::get_in(&database, loaded.project.id, imported.id)
                .unwrap()
                .status,
            Status::Todo
        );
        update.task_config = Patch::Value(Some(TaskConfig::AskUser {
            tab_id: "new-tab".into(),
            agent_id: "new-agent".into(),
            agent_name: "New reviewer".into(),
        }));
        store::update_in(&database, loaded.project.id, imported.id, update).unwrap();
        queue.set_playing(true).await.unwrap();
        let (id, imported_release) = next_attempt(&mut attempts).await;
        assert_eq!(id, imported.id);
        assert_eq!(source.state().await.active_task_ids, vec![original.id]);
        imported_release.send(()).unwrap();
        wait_queue(&queue, |state| state.active_task_ids.is_empty()).await;
        source_release.send(()).unwrap();
        wait_queue(&source, |state| state.active_task_ids.is_empty()).await;
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn imported_human_wait_has_no_source_owner_until_explicit_play() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("import-human.sqlite3");
        let saves = directory.path().join("saves");
        store::test_initialize(&database).unwrap();
        let mut human = input("Review evidence");
        human.task_kind = TaskKind::PromptUserToCompleteTask;
        let original = store::create(&database, human).unwrap();
        let (executor, mut attempts) = observed_executor();
        let queues = ProjectQueues::new(database.clone(), executor, UsageGuard::disabled());
        let source = queues
            .for_project(crate::types::DEFAULT_PROJECT_ID)
            .unwrap();
        source.set_playing(true).await.unwrap();
        let saved = crate::project_saves::save(&database, &saves, crate::types::DEFAULT_PROJECT_ID)
            .unwrap();
        let loaded = crate::project_saves::load(&database, &saves, &saved.filename).unwrap();
        let imported = store::list_in(&database, loaded.project.id)
            .unwrap()
            .remove(0);
        let queue = queues.for_project(loaded.project.id).unwrap();
        let completion = || QuestionAnswer::PromptUserToCompleteTask {
            outcome: HumanOutcome::Finished,
            response: Some("Reviewed independently".into()),
        };
        assert!(
            resolve_human_fixture(&database, &queue, imported.id, completion())
                .await
                .is_err()
        );
        assert!(
            resolve_human_fixture(&database, &queue, original.id, completion())
                .await
                .is_err()
        );
        assert_eq!(
            store::get_in(&database, loaded.project.id, imported.id).unwrap(),
            imported
        );
        assert!(queue.set_playing(true).await.is_err());
        crate::project_binding::test_authorize(&database, loaded.project.id).unwrap();
        queue.set_playing(true).await.unwrap();
        assert_eq!(queue.state().await.active_task_ids, vec![imported.id]);
        assert!(queue.state().await.playing);
        assert!(
            resolve_human_fixture(&database, &queue, original.id, completion())
                .await
                .is_err()
        );
        let completed = resolve_human_fixture(&database, &queue, imported.id, completion())
            .await
            .unwrap();
        assert_eq!(completed.status, Status::Done);
        assert_eq!(source.state().await.active_task_ids, vec![original.id]);
        assert_eq!(
            store::get(&database, original.id).unwrap().execution_state,
            ExecutionState::Running
        );
        resolve_human_fixture(&database, &source, original.id, completion())
            .await
            .unwrap();
        assert!(attempts.try_recv().is_err());
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn human_completion_resumes_only_when_playback_and_quota_allow_it() {
        for (manual_pause, quota_pause) in [(false, false), (true, false), (false, true)] {
            let directory = tempdir().unwrap();
            let database = directory.path().join("human-resumption.sqlite3");
            store::test_initialize(&database).unwrap();
            let mut human = input("Review");
            human.task_kind = TaskKind::PromptUserToCompleteTask;
            let human = store::create(&database, human).unwrap();
            let next = store::create(&database, input("Continue")).unwrap();
            let (usage, receiver) = watch::channel(crate::usage::UsageStatus::default());
            let (executor, mut attempts) = observed_executor();
            let runner = QueueRunner::new(
                database.clone(),
                executor,
                UsageGuard::from_receiver(receiver),
            );

            runner.set_playing(true).await.unwrap();
            let waiting = runner.set_playing(true).await.unwrap();
            assert!(waiting.playing);
            assert!(waiting.error.is_none());
            assert_eq!(waiting.active_task_ids, vec![human.id]);
            assert!(attempts.try_recv().is_err());
            assert_eq!(store::get(&database, next.id).unwrap().status, Status::Todo);
            if manual_pause {
                runner.set_playing(false).await.unwrap();
            }
            if quota_pause {
                usage.send_modify(|status| status.paused = true);
                wait_queue(&runner, |state| state.usage.paused).await;
            }
            resolve_human_fixture(
                &database,
                &runner,
                human.id,
                QuestionAnswer::PromptUserToCompleteTask {
                    outcome: HumanOutcome::Finished,
                    response: None,
                },
            )
            .await
            .unwrap();
            if manual_pause || quota_pause {
                assert!(runner.state().await.active_task_ids.is_empty());
                assert_eq!(store::get(&database, next.id).unwrap().status, Status::Todo);
                assert!(attempts.try_recv().is_err());
            }
            if quota_pause {
                usage.send_modify(|status| status.paused = false);
            }
            if manual_pause {
                // A quota notification must not turn a deliberate Pause into Play.
                usage.send_modify(|status| status.paused = false);
                runner.set_playing(false).await.unwrap();
                assert!(attempts.try_recv().is_err());
                runner.set_playing(true).await.unwrap();
            }
            let (id, release) = next_attempt(&mut attempts).await;
            assert_eq!(id, next.id);
            release.send(()).unwrap();
            wait_queue(&runner, |state| state.active_task_ids.is_empty()).await;
            runner.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn usage_release_resumes_playing_projects_but_never_manual_pause_or_preemption() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("usage-projects.sqlite3");
        store::test_initialize(&database).unwrap();
        let other = store::test_create_project(&database, "Other".into()).unwrap();
        let first = store::create(&database, input("First")).unwrap();
        let first_next = store::create(&database, input("First next")).unwrap();
        let second = store::create_in(&database, other.id, input("Second")).unwrap();
        let second_next = store::create_in(&database, other.id, input("Second next")).unwrap();
        let (usage, receiver) = watch::channel(crate::usage::UsageStatus::default());
        let (executor, mut attempts) = observed_executor();
        let queues = ProjectQueues::new(
            database.clone(),
            executor.clone(),
            UsageGuard::from_receiver(receiver),
        );
        let default = queues
            .for_project(crate::types::DEFAULT_PROJECT_ID)
            .unwrap();
        let independent = queues.for_project(other.id).unwrap();
        default.set_playing(true).await.unwrap();
        independent.set_playing(true).await.unwrap();
        let mut releases = HashMap::new();
        for _ in 0..2 {
            let (id, release) = next_attempt(&mut attempts).await;
            releases.insert(id, release);
        }
        assert!(releases.contains_key(&first.id) && releases.contains_key(&second.id));
        usage.send_modify(|status| status.paused = true);
        wait_queue(&default, |state| state.usage.paused).await;
        wait_queue(&independent, |state| state.usage.paused).await;
        let before = store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID).unwrap();
        assert!(matches!(
            default.set_status(first_next.id, Status::Doing).await,
            Err(QueueError::Workflow(WorkflowError::Conflict(_)))
        ));
        assert_eq!(
            store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID).unwrap(),
            before
        );
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        default.set_playing(false).await.unwrap();
        for release in releases.into_values() {
            release.send(()).unwrap();
        }
        wait_queue(&default, |state| state.active_task_ids.is_empty()).await;
        wait_queue(&independent, |state| state.active_task_ids.is_empty()).await;
        assert!(independent.state().await.playing);
        assert_eq!(
            store::get_in(&database, other.id, second_next.id)
                .unwrap()
                .status,
            Status::Todo
        );
        assert!(attempts.try_recv().is_err());
        usage.send_modify(|status| status.paused = false);
        // No Play, request, or external scheduling poll is needed to dispatch this task.
        let (id, release) = next_attempt(&mut attempts).await;
        assert_eq!(id, second_next.id);
        wait_queue(&default, |state| !state.usage.paused).await;
        assert!(!default.state().await.playing);
        assert_eq!(
            store::get(&database, first_next.id).unwrap().status,
            Status::Todo
        );
        assert!(attempts.try_recv().is_err());
        release.send(()).unwrap();
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn play_during_usage_hold_preserves_failed_task_retry_intent() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("usage-retry.sqlite3");
        store::test_initialize(&database).unwrap();
        let task = store::create(&database, input("Retry deliberately")).unwrap();
        let claimed = store::claim_task(&database, false).unwrap().unwrap();
        store::finish_execution(
            &database,
            task.id,
            claimed.execution_attempt.unwrap(),
            false,
            "",
            Some("previous failure"),
            &[],
            false,
        )
        .unwrap();
        let (usage, receiver) = watch::channel(crate::usage::UsageStatus {
            paused: true,
            ..Default::default()
        });
        let (executor, mut attempts) = observed_executor();
        let queue = QueueRunner::new(
            database.clone(),
            executor,
            UsageGuard::from_receiver(receiver),
        );
        let state = queue.set_playing(true).await.unwrap();
        assert!(state.playing && state.usage.paused);
        assert!(state.error.is_none());
        assert!(attempts.try_recv().is_err());
        usage.send_modify(|status| status.paused = false);
        let (id, release) = next_attempt(&mut attempts).await;
        assert_eq!(id, task.id);
        queue.set_playing(false).await.unwrap();
        release.send(()).unwrap();
        wait_queue(&queue, |state| state.active_task_ids.is_empty()).await;
        assert_eq!(store::get(&database, task.id).unwrap().status, Status::Done);
        queue.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn doing_preempts_and_runs_interrupted_task_before_earlier_todo_entries() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("preempt.sqlite3");
        store::test_initialize(&database).unwrap();
        let earlier = store::create(&database, input("Earlier Todo")).unwrap();
        let done = store::create(&database, input("Already Done")).unwrap();
        store::set_status(&database, done.id, Status::Done).unwrap();
        let previous = store::create(&database, input("Active behind Todo")).unwrap();
        let remaining = store::create(&database, input("Remaining Todo")).unwrap();
        let selected = store::create(&database, input("Selected")).unwrap();
        store::set_status(&database, previous.id, Status::Doing).unwrap();
        let (executor, mut attempts) = observed_executor();
        let runner = QueueRunner::new(
            database.clone(),
            executor,
            crate::usage::UsageGuard::disabled(),
        );
        runner.set_playing(true).await.unwrap();
        let (id, _interrupted_release) = next_attempt(&mut attempts).await;
        assert_eq!(id, previous.id);
        runner.set_playing(false).await.unwrap();
        let before = store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID).unwrap();

        let TaskStatusResult::Task(started) =
            runner.set_status(selected.id, Status::Doing).await.unwrap()
        else {
            panic!("standard task was deleted")
        };
        assert_eq!(started.status, Status::Doing);
        assert_eq!(started.execution_state, ExecutionState::Running);
        assert!(runner.state().await.playing);
        let interrupted = store::get(&database, previous.id).unwrap();
        assert_eq!(interrupted.status, Status::Todo);
        assert_eq!(interrupted.execution_state, ExecutionState::Idle);
        assert_eq!(interrupted.execution_error, None);
        let after = store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID).unwrap();
        assert_eq!(
            after.tasks.iter().map(|task| task.id).collect::<Vec<_>>(),
            vec![selected.id, previous.id, earlier.id, done.id, remaining.id]
        );
        assert!(matches!(
            runner
                .reorder(ReorderTasks {
                    expected_version: before.ordering_version,
                    task_ids: before.tasks.iter().map(|task| task.id).collect(),
                })
                .await,
            Err(QueueError::Store(store::StoreError::OrderingConflict))
        ));
        for expected in [selected.id, previous.id, earlier.id, remaining.id] {
            let (id, release) = next_attempt(&mut attempts).await;
            assert_eq!(id, expected);
            release.send(()).unwrap();
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while runner
                .state()
                .await
                .active_task_ids
                .first()
                .copied()
                .is_some()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(attempts.try_recv().is_err());
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn doing_waits_for_cleanup_even_when_the_request_disconnects() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("barrier.sqlite3");
        store::test_initialize(&database).unwrap();
        let previous = store::create(&database, input("Previous")).unwrap();
        let selected = store::create(&database, input("Selected")).unwrap();
        let (executor, mut attempts) = observed_executor();
        let (release_cleanup, cleanup) = oneshot::channel();
        *executor.cleanup.lock().await = Some(cleanup);
        let runner = QueueRunner::new(
            database.clone(),
            executor.clone(),
            crate::usage::UsageGuard::disabled(),
        );
        runner.set_playing(true).await.unwrap();
        let (id, _previous_release) = next_attempt(&mut attempts).await;
        assert_eq!(id, previous.id);
        let before = store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID).unwrap();
        let (reply, disconnected) = oneshot::channel();
        runner
            .requests
            .send(Request::Status(selected.id, Status::Doing, reply))
            .await
            .unwrap();
        drop(disconnected);
        tokio::time::timeout(Duration::from_secs(2), executor.cleanup_started.notified())
            .await
            .unwrap();
        assert_eq!(
            store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID).unwrap(),
            before
        );
        assert_eq!(runner.state().await.active_task_ids, vec![previous.id]);
        assert!(!runner.state().await.playing);
        assert!(
            attempts.try_recv().is_err(),
            "nothing starts before cleanup acknowledges"
        );

        release_cleanup.send(Ok(())).unwrap();
        let (id, _selected_release) = next_attempt(&mut attempts).await;
        assert_eq!(id, selected.id);
        assert_eq!(
            store::get(&database, previous.id).unwrap().status,
            Status::Todo
        );
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn doing_cleanup_failure_retains_claim_and_never_launches_the_target() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("cleanup-failure.sqlite3");
        store::test_initialize(&database).unwrap();
        let previous = store::create(&database, input("Previous")).unwrap();
        let selected = store::create(&database, input("Selected")).unwrap();
        let (executor, mut attempts) = observed_executor();
        let (release_cleanup, cleanup) = oneshot::channel();
        *executor.cleanup.lock().await = Some(cleanup);
        let runner = QueueRunner::new(
            database.clone(),
            executor.clone(),
            crate::usage::UsageGuard::disabled(),
        );
        runner.set_playing(true).await.unwrap();
        let (_, _previous_release) = next_attempt(&mut attempts).await;
        let before = store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID).unwrap();
        let (reply, response) = oneshot::channel();
        runner
            .requests
            .send(Request::Status(selected.id, Status::Doing, reply))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), executor.cleanup_started.notified())
            .await
            .unwrap();
        release_cleanup
            .send(Err("owned descendant still alive".into()))
            .unwrap();
        assert!(matches!(
            response.await.unwrap(),
            Err(QueueError::Unavailable(_))
        ));
        assert_eq!(
            store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID).unwrap(),
            before
        );
        let state = runner.state().await;
        assert_eq!(state.active_task_ids, vec![previous.id]);
        assert!(!state.playing);
        assert!(state.error.is_some());
        assert!(runner.set_playing(true).await.is_err());
        assert!(attempts.try_recv().is_err());
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn doing_idempotence_and_preflight_failures_do_not_cancel_active_work() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("preflight.sqlite3");
        store::test_initialize(&database).unwrap();
        let previous = store::create(&database, input("Previous")).unwrap();
        let selected = store::create(&database, input("Selected")).unwrap();
        let other = store::test_create_project(&database, "Other".into()).unwrap();
        let foreign = store::create_in(&database, other.id, input("Foreign")).unwrap();
        let (executor, mut attempts) = observed_executor();
        let runner = QueueRunner::new(
            database.clone(),
            executor.clone(),
            crate::usage::UsageGuard::disabled(),
        );
        let running = runner.set_status(previous.id, Status::Doing).await.unwrap();
        let (_, _previous_release) = next_attempt(&mut attempts).await;
        runner.set_playing(false).await.unwrap();
        let before = store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID).unwrap();
        assert_eq!(
            serde_json::to_value(runner.set_status(previous.id, Status::Doing).await.unwrap())
                .unwrap(),
            serde_json::to_value(running).unwrap(),
        );
        assert!(
            !runner.state().await.playing,
            "repeating Doing must not resume playback"
        );
        for id in [foreign.id, Uuid::new_v4()] {
            assert!(matches!(
                runner.set_status(id, Status::Doing).await,
                Err(QueueError::Store(store::StoreError::NotFound))
            ));
        }
        executor
            .unavailable
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(
            runner.set_status(selected.id, Status::Doing).await,
            Err(QueueError::Unavailable(_))
        ));
        assert_eq!(
            store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID).unwrap(),
            before
        );
        assert_eq!(
            store::get_in(&database, other.id, foreign.id).unwrap(),
            foreign
        );
        assert_eq!(runner.state().await.active_task_ids, vec![previous.id]);
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(attempts.try_recv().is_err());
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn prerequisite_rejections_do_not_preempt_or_clean_up_an_active_attempt() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("prerequisite-preflight.sqlite3");
        store::test_initialize(&database).unwrap();
        let mut prerequisite = input("Initially satisfied");
        prerequisite.model = Some("provider/setup".into());
        let prerequisite = store::create(&database, prerequisite).unwrap();
        store::set_status(&database, prerequisite.id, Status::Done).unwrap();
        let mut previous = input("Current owner");
        previous.prerequisite_ids = vec![prerequisite.id];
        let previous = store::create(&database, previous).unwrap();
        let mut selected = input("Blocked successor");
        selected.model = Some("provider/dependent".into());
        selected.prerequisite_ids = vec![previous.id];
        let selected = store::create(&database, selected).unwrap();
        let (executor, mut attempts) = observed_executor();
        let runner = QueueRunner::new(database.clone(), executor.clone(), UsageGuard::disabled());
        runner.set_status(previous.id, Status::Doing).await.unwrap();
        let (id, _completion) = next_attempt(&mut attempts).await;
        assert_eq!(id, previous.id);
        runner.set_playing(false).await.unwrap();
        runner
            .set_status(prerequisite.id, Status::Todo)
            .await
            .unwrap();
        let active = store::get(&database, previous.id).unwrap();
        // Gates apply to new admission only, not to an already-running no-op.
        let TaskStatusResult::Task(repeated) =
            runner.set_status(previous.id, Status::Doing).await.unwrap()
        else {
            panic!("running task was deleted");
        };
        assert_eq!(repeated, active);
        let before = store::list(&database).unwrap();
        assert!(matches!(
            runner.set_status(selected.id, Status::Doing).await,
            Err(QueueError::Store(store::StoreError::Conflict(_)))
        ));
        assert!(matches!(
            runner.delete(previous.id).await,
            Err(QueueError::Store(store::StoreError::Conflict(_)))
        ));
        assert_eq!(store::list(&database).unwrap(), before);
        // A manual Done is allowed, but restarting it must still check prerequisites.
        runner.set_status(selected.id, Status::Done).await.unwrap();
        let completed = store::get(&database, selected.id).unwrap();
        assert!(completed.blocked_by.is_empty());
        assert!(matches!(
            runner.set_status(selected.id, Status::Doing).await,
            Err(QueueError::Store(store::StoreError::Conflict(_)))
        ));
        assert_eq!(store::get(&database, selected.id).unwrap(), completed);
        assert_eq!(store::get(&database, previous.id).unwrap(), active);
        let state = runner.state().await;
        assert_eq!(state.active_task_ids, vec![previous.id]);
        assert!(!state.playing);
        assert!(state.error.is_none());
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(attempts.try_recv().is_err());
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn referenced_afk_dialog_rejects_start_and_active_deletion_before_cleanup() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("prerequisite-afk.sqlite3");
        store::test_initialize(&database).unwrap();
        let previous = store::create(&database, input("Current owner")).unwrap();
        let mut dialog = input("Required human decision");
        dialog.task_kind = TaskKind::AskUser;
        dialog.task_config = Some(TaskConfig::AskUser {
            tab_id: "tab".into(),
            agent_id: "agent".into(),
            agent_name: "Agent".into(),
        });
        let dialog = store::create(&database, dialog).unwrap();
        let mut selected = input("Requires human decision");
        selected.prerequisite_ids = vec![dialog.id];
        store::create(&database, selected).unwrap();
        let (executor, mut attempts) = observed_executor();
        let queues = ProjectQueues::new(database.clone(), executor.clone(), UsageGuard::disabled());
        let queue = queues.for_project(previous.project_id).unwrap();
        queue.set_status(previous.id, Status::Doing).await.unwrap();
        let (_, _previous_completion) = next_attempt(&mut attempts).await;
        queues
            .set_user_presence(UserPresence {
                mode: UserMode::Afk,
            })
            .await
            .unwrap();
        let before = store::list(&database).unwrap();
        assert!(matches!(
            queue.set_status(dialog.id, Status::Doing).await,
            Err(QueueError::Store(store::StoreError::Conflict(_)))
        ));
        assert_eq!(store::list(&database).unwrap(), before);
        assert_eq!(queue.state().await.active_task_ids, vec![previous.id]);
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        queues
            .set_user_presence(UserPresence {
                mode: UserMode::Active,
            })
            .await
            .unwrap();
        queue.set_status(dialog.id, Status::Doing).await.unwrap();
        let (id, _dialog_completion) = next_attempt(&mut attempts).await;
        assert_eq!(id, dialog.id);
        let active = store::get(&database, dialog.id).unwrap();
        let cancellations = executor
            .cancellations
            .load(std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(
            queues
                .set_user_presence(UserPresence {
                    mode: UserMode::Afk
                })
                .await,
            Err(QueueError::Store(store::StoreError::Conflict(_)))
        ));
        assert_eq!(store::get(&database, dialog.id).unwrap(), active);
        assert_eq!(queue.state().await.active_task_ids, vec![dialog.id]);
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            cancellations
        );
        assert!(
            store::snapshot_in(&database, previous.project_id)
                .unwrap()
                .afk_deletions
                .is_empty()
        );
        assert!(attempts.try_recv().is_err());
        queues
            .set_user_presence(UserPresence {
                mode: UserMode::Active,
            })
            .await
            .unwrap();
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn done_to_doing_starts_but_other_status_changes_keep_existing_pause_behavior() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("transitions.sqlite3");
        store::test_initialize(&database).unwrap();
        let previous = store::create(&database, input("Previous")).unwrap();
        let selected = store::create(&database, input("Selected")).unwrap();
        let (executor, mut attempts) = observed_executor();
        let runner = QueueRunner::new(
            database.clone(),
            executor.clone(),
            crate::usage::UsageGuard::disabled(),
        );
        runner.set_status(previous.id, Status::Doing).await.unwrap();
        let (_, _previous_release) = next_attempt(&mut attempts).await;
        runner.set_status(selected.id, Status::Done).await.unwrap();
        assert!(runner.state().await.playing);
        assert_eq!(runner.state().await.active_task_ids, vec![previous.id]);
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        let TaskStatusResult::Task(started) =
            runner.set_status(selected.id, Status::Doing).await.unwrap()
        else {
            panic!("standard task was deleted")
        };
        assert_eq!(started.execution_state, ExecutionState::Running);
        let (id, _selected_release) = next_attempt(&mut attempts).await;
        assert_eq!(id, selected.id);
        let TaskStatusResult::Task(done) =
            runner.set_status(selected.id, Status::Done).await.unwrap()
        else {
            panic!("completed task was deleted")
        };
        assert_eq!(done.status, Status::Done);
        assert!(!runner.state().await.playing);
        assert!(runner.state().await.active_task_ids.is_empty());
        let TaskStatusResult::Task(todo) =
            runner.set_status(selected.id, Status::Todo).await.unwrap()
        else {
            panic!("queued task was deleted")
        };
        assert_eq!(todo.execution_state, ExecutionState::Idle);
        assert_eq!(todo.execution_error, None);
        assert_eq!(todo.execution_output, None);
        runner.set_status(selected.id, Status::Doing).await.unwrap();
        let (id, _retry_release) = next_attempt(&mut attempts).await;
        assert_eq!(id, selected.id);
        let TaskStatusResult::Task(todo) =
            runner.set_status(selected.id, Status::Todo).await.unwrap()
        else {
            panic!("queued task was deleted")
        };
        assert_eq!(todo.status, Status::Todo);
        assert_eq!(todo.execution_state, ExecutionState::Idle);
        assert!(!runner.state().await.playing);
        assert!(runner.state().await.active_task_ids.is_empty());
        assert!(attempts.try_recv().is_err());
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn doing_human_interactions_pause_and_preempt_without_resuming_on_repeat() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("human-start.sqlite3");
        store::test_initialize(&database).unwrap();
        let mut human = input("Prompt user to complete task");
        human.task_kind = TaskKind::PromptUserToCompleteTask;
        let human = store::create(&database, human).unwrap();
        let mut dialog = input("Ask user");
        dialog.task_kind = TaskKind::AskUser;
        dialog.space_id = Some("workspace".into());
        dialog.task_config = Some(TaskConfig::AskUser {
            tab_id: "tab".into(),
            agent_id: "agent".into(),
            agent_name: "Reviewer".into(),
        });
        let dialog = store::create(&database, dialog).unwrap();
        let selected = store::create(&database, input("Automated")).unwrap();
        let (executor, mut attempts) = observed_executor();
        let runner = QueueRunner::new(
            database.clone(),
            executor,
            crate::usage::UsageGuard::disabled(),
        );
        let TaskStatusResult::Task(started) =
            runner.set_status(human.id, Status::Doing).await.unwrap()
        else {
            panic!("active-mode prompt user to complete task was deleted")
        };
        assert_eq!(started.execution_state, ExecutionState::Running);
        assert!(runner.state().await.playing);
        runner.set_playing(false).await.unwrap();
        assert!(attempts.try_recv().is_err());
        assert_eq!(
            serde_json::to_value(runner.set_status(human.id, Status::Doing).await.unwrap())
                .unwrap(),
            serde_json::to_value(TaskStatusResult::Task(started)).unwrap(),
        );
        assert!(!runner.state().await.playing);
        runner.set_status(dialog.id, Status::Doing).await.unwrap();
        let (id, _dialog_release) = next_attempt(&mut attempts).await;
        assert_eq!(id, dialog.id);
        assert!(runner.state().await.playing);
        runner.set_playing(false).await.unwrap();
        runner.set_status(dialog.id, Status::Doing).await.unwrap();
        assert!(!runner.state().await.playing);
        assert!(attempts.try_recv().is_err());
        runner.set_status(selected.id, Status::Doing).await.unwrap();
        let (id, _selected_release) = next_attempt(&mut attempts).await;
        assert_eq!(id, selected.id);
        assert!(runner.state().await.playing);
        assert_eq!(
            store::get(&database, dialog.id).unwrap().execution_state,
            ExecutionState::Idle
        );
        assert_eq!(
            store::get(&database, human.id).unwrap().status,
            Status::Todo
        );
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn doing_rejects_a_waiting_workflow_without_releasing_its_attempt() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("workflow-owner.sqlite3");
        store::test_initialize(&database).unwrap();
        let selected = store::create(&database, input("Ordinary task")).unwrap();
        let (executor, mut attempts) = observed_executor();
        let runner = QueueRunner::new(
            database.clone(),
            executor.clone(),
            crate::usage::UsageGuard::disabled(),
        );
        let workflow = runner
            .create_workflow(WorkflowDefinition {
                name: "Waiting workflow".into(),
                nodes: vec![workflow::Node {
                    id: "review".into(),
                    title: "Review".into(),
                    operation: Operation::Manual {
                        prompt: "Approve".into(),
                    },
                    metadata: serde_json::json!({}),
                }],
                edges: vec![],
                loops: vec![],
                max_steps: 10,
                time_limit_seconds: 60,
                metadata: serde_json::json!({}),
            })
            .await
            .unwrap();
        let run = runner
            .start_workflow(
                workflow.id,
                StartInput {
                    inputs: serde_json::json!({}),
                },
            )
            .await
            .unwrap();
        let waiting = runner
            .control_workflow(
                run.id,
                Control {
                    action: Action::Resume,
                    node_id: None,
                    evidence: None,
                    revision: None,
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            runner.set_status(selected.id, Status::Doing).await,
            Err(QueueError::Workflow(WorkflowError::Conflict(_)))
        ));
        assert_eq!(
            serde_json::to_value(runner.workflow_run(run.id).await.unwrap()).unwrap(),
            serde_json::to_value(waiting).unwrap()
        );
        assert_eq!(store::get(&database, selected.id).unwrap(), selected);
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(attempts.try_recv().is_err());
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn reserved_manual_answer_recovers_once_without_resuming_paused_successor() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("manual-recovery.sqlite3");
        store::test_initialize(&database).unwrap();
        let definition: WorkflowDefinition = serde_json::from_value(serde_json::json!({
            "name":"Manual recovery",
            "nodes":[
                {"id":"review","title":"Review","operation":{"type":"manual","prompt":"Literal\nreview prompt"},"metadata":{}},
                {"id":"next","title":"Next","operation":{"type":"manual","prompt":"Separate wait"},"metadata":{}}
            ],
            "edges":[{"id":"edge","sources":["review"],"target":"next","join":"all","condition":null,"loop_back":false}],
            "loops":[],"max_steps":10,"time_limit_seconds":60,"metadata":{}
        })).unwrap();
        let definition = workflow::create(&database, definition).unwrap();
        let mut run = workflow::start(
            &database,
            definition.id,
            StartInput {
                inputs: serde_json::json!({}),
            },
        )
        .unwrap();
        run.control(
            &Control {
                action: Action::Resume,
                node_id: None,
                evidence: None,
                revision: None,
            },
            None,
        )
        .unwrap();
        let (attempt, _) = run.claim(false).unwrap().unwrap();
        workflow::save_run(&database, &run).unwrap();
        let question = questions::for_source(
            &database,
            &QuestionSource::Manual {
                run_id: run.id,
                attempt_id: attempt,
            },
        )
        .unwrap();
        let output = serde_json::json!({"record":"line one\nline two","approved":true});
        let answer = QuestionAnswer::Manual {
            output: output.clone(),
            error: None,
        };
        questions::reserve(&database, question.id, &answer).unwrap();
        assert_eq!(
            questions::get(&database, question.id).unwrap().status,
            QuestionStatus::Pending
        );
        // Persisted state models a process exit after reservation, before source application.
        let (executor, mut dispatched) = observed_executor();
        let runner = QueueRunner::new(database.clone(), executor, UsageGuard::disabled());
        let recovered = runner.workflow_run(run.id).await.unwrap();
        assert!(recovered.paused);
        assert_eq!(
            recovered
                .nodes
                .iter()
                .find(|node| node.id == "review")
                .unwrap()
                .output,
            Some(output.clone())
        );
        assert_eq!(recovered.attempts.len(), 1);
        assert_eq!(
            questions::get(&database, question.id).unwrap().answer,
            Some(answer.clone())
        );
        runner.answer_question(question.id, answer).await.unwrap();
        let replayed = runner
            .complete_workflow(
                run.id,
                Completion {
                    attempt_id: attempt,
                    output,
                    error: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(replayed.attempts.len(), 1);
        assert!(
            runner
                .answer_question(
                    question.id,
                    QuestionAnswer::Manual {
                        output: serde_json::json!(false),
                        error: None
                    }
                )
                .await
                .is_err()
        );
        assert!(dispatched.try_recv().is_err());
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn doing_never_reclaims_an_unowned_running_task() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("unowned.sqlite3");
        store::test_initialize(&database).unwrap();
        let unowned = store::create(&database, input("Unowned running task")).unwrap();
        let selected = store::create(&database, input("Selected")).unwrap();
        store::claim_task(&database, false).unwrap().unwrap();
        let before = store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID).unwrap();
        let (executor, mut attempts) = observed_executor();
        let runner = QueueRunner::new(
            database.clone(),
            executor.clone(),
            crate::usage::UsageGuard::disabled(),
        );
        for id in [unowned.id, selected.id] {
            assert!(matches!(
                runner.set_status(id, Status::Doing).await,
                Err(QueueError::Store(store::StoreError::RunningConflict))
            ));
        }
        assert_eq!(
            store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID).unwrap(),
            before
        );
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(attempts.try_recv().is_err());
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn doing_preemption_leaves_another_projects_active_execution_untouched() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("isolated-start.sqlite3");
        store::test_initialize(&database).unwrap();
        let previous = store::create(&database, input("Previous")).unwrap();
        let selected = store::create(&database, input("Selected")).unwrap();
        let other = store::test_create_project(&database, "Other".into()).unwrap();
        let foreign = store::create_in(&database, other.id, input("Independent")).unwrap();
        let (executor, mut attempts) = observed_executor();
        let queues = ProjectQueues::new(
            database.clone(),
            executor,
            crate::usage::UsageGuard::disabled(),
        );
        let default = queues
            .for_project(crate::types::DEFAULT_PROJECT_ID)
            .unwrap();
        let independent = queues.for_project(other.id).unwrap();
        default
            .set_status(previous.id, Status::Doing)
            .await
            .unwrap();
        let (id, _previous_release) = next_attempt(&mut attempts).await;
        assert_eq!(id, previous.id);
        independent
            .set_status(foreign.id, Status::Doing)
            .await
            .unwrap();
        let (id, _foreign_release) = next_attempt(&mut attempts).await;
        assert_eq!(id, foreign.id);
        let before = store::snapshot_in(&database, other.id).unwrap();
        store::select_project(&database, other.id).unwrap();
        default
            .set_status(selected.id, Status::Doing)
            .await
            .unwrap();
        let (id, _selected_release) = next_attempt(&mut attempts).await;
        assert_eq!(id, selected.id);
        assert_eq!(store::snapshot_in(&database, other.id).unwrap(), before);
        assert_eq!(independent.state().await.active_task_ids, vec![foreign.id]);
        assert!(independent.state().await.playing);
        assert_eq!(
            store::get(&database, previous.id).unwrap().status,
            Status::Todo
        );
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn duplicate_active_task_preserves_playback_and_reordered_successors() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("order.sqlite3");
        store::test_initialize(&database).unwrap();
        let first = store::create(&database, input("First")).unwrap();
        let second = store::create(&database, input("Second")).unwrap();
        let third = store::create(&database, input("Third")).unwrap();
        let release = Arc::new(Notify::new());
        let runner = QueueRunner::new(
            database.clone(),
            Arc::new(Controlled {
                release: release.clone(),
                stopped: Arc::new(Notify::new()),
            }),
            crate::usage::UsageGuard::disabled(),
        );
        runner.set_playing(true).await.unwrap();
        let active = store::get(&database, first.id).unwrap();
        let duplicate = runner.duplicate(first.id).await.unwrap();
        assert_eq!(store::get(&database, first.id).unwrap(), active);
        assert_eq!(duplicate.status, Status::Todo);
        assert_eq!(duplicate.execution_state, ExecutionState::Idle);
        assert!(runner.state().await.playing);
        assert_eq!(runner.state().await.active_task_ids, vec![first.id]);
        let snapshot = store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID).unwrap();
        assert_eq!(
            snapshot
                .tasks
                .iter()
                .map(|task| task.id)
                .collect::<Vec<_>>(),
            vec![first.id, duplicate.id, second.id, third.id]
        );
        let reordered = runner
            .reorder(ReorderTasks {
                expected_version: snapshot.ordering_version,
                task_ids: vec![first.id, third.id, duplicate.id, second.id],
            })
            .await
            .unwrap();
        assert_eq!(
            reordered
                .tasks
                .iter()
                .map(|task| task.id)
                .collect::<Vec<_>>(),
            vec![first.id, third.id, duplicate.id, second.id]
        );
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), async {
            while runner.state().await.active_task_ids.first().copied() != Some(third.id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            store::get(&database, first.id).unwrap().status,
            Status::Done
        );
        assert_eq!(
            store::get(&database, duplicate.id).unwrap().status,
            Status::Todo
        );
        runner.set_playing(false).await.unwrap();
        let paused_copy = runner.duplicate(third.id).await.unwrap();
        assert!(!runner.state().await.playing);
        assert_eq!(runner.state().await.active_task_ids, vec![third.id]);
        assert_eq!(
            store::get(&database, paused_copy.id).unwrap().status,
            Status::Todo
        );
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn pause_finishes_without_promotion_and_disconnected_last_owner_delete_drains() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("tasks.sqlite3");
        store::test_initialize(&database).unwrap();
        let first = store::create(&database, input("First")).unwrap();
        let second = store::create(&database, input("Second")).unwrap();
        let release = Arc::new(Notify::new());
        let stopped = Arc::new(Notify::new());
        let runner = QueueRunner::new(
            database.clone(),
            Arc::new(Controlled {
                release: release.clone(),
                stopped: stopped.clone(),
            }),
            crate::usage::UsageGuard::disabled(),
        );
        runner.set_playing(true).await.unwrap();
        runner.set_playing(false).await.unwrap();
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), async {
            while runner
                .state()
                .await
                .active_task_ids
                .first()
                .copied()
                .is_some()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            store::get(&database, first.id).unwrap().execution_state,
            ExecutionState::Succeeded
        );
        assert_eq!(
            store::get(&database, second.id).unwrap().status,
            Status::Todo
        );
        // Completed tasks still own a shared reference. Remove that idle reference
        // before testing cancellation of the last active owner by a disconnected caller.
        runner.delete(first.id).await.unwrap();
        runner.set_playing(true).await.unwrap();
        let (reply, disconnected) = oneshot::channel();
        runner
            .requests
            .send(Request::Delete(second.id, reply))
            .await
            .unwrap();
        drop(disconnected);
        tokio::time::timeout(Duration::from_secs(2), stopped.notified())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while store::get(&database, second.id).is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!runner.state().await.playing);
        runner.shutdown().await.unwrap();
    }

    struct FailOnce {
        attempted: mpsc::UnboundedSender<Uuid>,
        first: std::sync::atomic::AtomicBool,
    }
    impl TaskExecutor for FailOnce {
        fn ready(&self) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn execute(&self, task: Task, _cancellation: Cancellation) -> ExecutionFuture {
            let fail = self.first.swap(false, std::sync::atomic::Ordering::SeqCst);
            self.attempted.send(task.id).unwrap();
            Box::pin(async move {
                if fail {
                    ExecutionResult::failure("model failure")
                } else {
                    ExecutionResult::success("done")
                }
            })
        }
        fn cancel(&self, _task: Task) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn close(&self) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn failure_requires_explicit_retry_then_fifo_and_idle_create_wake() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("tasks.sqlite3");
        store::test_initialize(&database).unwrap();
        let first = store::create(&database, input("First")).unwrap();
        let second = store::create(&database, input("Second")).unwrap();
        let (attempted, mut attempts) = mpsc::unbounded_channel();
        let executor = Arc::new(FailOnce {
            attempted,
            first: std::sync::atomic::AtomicBool::new(true),
        });
        let runner = QueueRunner::new(
            database.clone(),
            executor.clone(),
            crate::usage::UsageGuard::disabled(),
        );
        runner.set_playing(true).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while runner
                .state()
                .await
                .active_task_ids
                .first()
                .copied()
                .is_some()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!runner.state().await.playing);
        assert_eq!(
            store::get(&database, first.id).unwrap().execution_state,
            ExecutionState::Failed
        );
        assert_eq!(
            store::get(&database, second.id).unwrap().status,
            Status::Todo
        );
        runner.shutdown().await.unwrap();
        let runner = QueueRunner::new(
            database.clone(),
            executor.clone(),
            crate::usage::UsageGuard::disabled(),
        );
        assert!(runner.state().await.error.is_some());
        let third = runner
            .create(input("Third"), Herdr::new(directory.path().to_owned()))
            .await
            .unwrap();
        assert_eq!(
            std::iter::from_fn(|| attempts.try_recv().ok()).collect::<Vec<_>>(),
            vec![first.id]
        );
        runner.set_playing(true).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while runner
                .state()
                .await
                .active_task_ids
                .first()
                .copied()
                .is_some()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            std::iter::from_fn(|| attempts.try_recv().ok()).collect::<Vec<_>>(),
            vec![first.id, second.id, third.id]
        );
        let fourth = runner
            .create(input("Fourth"), Herdr::new(directory.path().to_owned()))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while runner
                .state()
                .await
                .active_task_ids
                .first()
                .copied()
                .is_some()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            store::get(&database, fourth.id).unwrap().status,
            Status::Done
        );
        runner.shutdown().await.unwrap();
    }
    #[tokio::test]
    async fn human_outcomes_pause_and_move_to_the_expected_column() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("tasks.sqlite3");
        store::test_initialize(&database).unwrap();
        let release = Arc::new(Notify::new());
        let stopped = Arc::new(Notify::new());
        let runner = QueueRunner::new(
            database.clone(),
            Arc::new(Controlled { release, stopped }),
            crate::usage::UsageGuard::disabled(),
        );

        let mut human = input("Inspect the release");
        human.task_kind = TaskKind::PromptUserToCompleteTask;
        let finished = store::create(&database, human.clone()).unwrap();
        runner.set_playing(true).await.unwrap();
        let state = runner.state().await;
        assert!(state.playing);
        assert_eq!(state.active_task_ids, vec![finished.id]);
        let resolved = resolve_human_fixture(
            &database,
            &runner,
            finished.id,
            QuestionAnswer::PromptUserToCompleteTask {
                outcome: HumanOutcome::Finished,
                response: Some("Release checklist signed.".into()),
            },
        )
        .await
        .unwrap();
        assert_eq!(resolved.status, Status::Done);
        assert_eq!(resolved.execution_state, ExecutionState::Succeeded);
        assert!(
            resolved
                .execution_output
                .as_deref()
                .unwrap()
                .contains("Release checklist signed.")
        );

        let cannot = store::create(&database, human).unwrap();
        runner.set_playing(true).await.unwrap();
        let resolved = resolve_human_fixture(
            &database,
            &runner,
            cannot.id,
            QuestionAnswer::PromptUserToCompleteTask {
                outcome: HumanOutcome::CannotComplete,
                response: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(resolved.status, Status::Todo);
        assert_eq!(resolved.execution_state, ExecutionState::Failed);
        assert!(!runner.state().await.playing);
        store::set_status(&database, cannot.id, Status::Done).unwrap();

        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn ask_user_answer_uses_the_active_prompt_and_completes_once() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("tasks.sqlite3");
        store::test_initialize(&database).unwrap();
        let release = Arc::new(Notify::new());
        let runner = QueueRunner::new(
            database.clone(),
            Arc::new(DialogAnswerer {
                release: release.clone(),
            }),
            crate::usage::UsageGuard::disabled(),
        );
        let mut input = input("Choose a release path");
        input.task_kind = TaskKind::AskUser;
        input.space_id = Some("workspace".into());
        input.task_config = Some(TaskConfig::AskUser {
            tab_id: "tab".into(),
            agent_id: "agent".into(),
            agent_name: "Reviewer".into(),
        });
        let mut successor = input.clone();
        successor.title = "Act on the decision".into();
        successor.task_kind = TaskKind::PromptUserToCompleteTask;
        successor.task_config = None;
        let task = store::create(&database, input).unwrap();
        let successor = store::create(&database, successor).unwrap();
        runner.set_playing(true).await.unwrap();
        let state = runner.state().await;
        assert_eq!(state.active_task_ids, vec![task.id]);
        assert_eq!(state.ask_user_prompt.as_ref().unwrap().prompt_id, "call-1");
        let session = questions::register_session(
            &database,
            crate::questions::QuestionSessionInput {
                session_id: "dialog-session".into(),
                instance_id: Uuid::new_v4(),
                title: "Reviewer".into(),
                cwd: directory.path().to_string_lossy().into_owned(),
                session_file: None,
            },
        )
        .unwrap();
        questions::bind_session(&database, &session.session_id, &task).unwrap();
        let question = questions::publish(
            &database,
            crate::questions::PublishQuestion {
                instance_id: session.instance_id,
                tool_call_id: "call-1".into(),
                intent: "Choose".into(),
                questions: vec![crate::questions::AskQuestion {
                    id: "choice".into(),
                    question: "Which option?".into(),
                    options: vec![],
                    header: None,
                    multi: false,
                    allow_custom_input: true,
                    recommended: None,
                }],
            },
        )
        .unwrap();
        let answer = QuestionAnswer::Submit {
            results: vec![crate::questions::AskResult {
                id: "choice".into(),
                selected_options: vec![],
                custom_input: Some("Use the safe rollout.".into()),
                note: None,
                timed_out: None,
            }],
        };
        runner
            .answer_question(question.id, answer.clone())
            .await
            .unwrap();
        assert_eq!(
            runner
                .answer_question(question.id, answer)
                .await
                .unwrap()
                .status,
            QuestionStatus::Answered
        );
        // Submitting a message leaves ownership and execution in place.
        let pending = runner.set_playing(true).await.unwrap();
        assert_eq!(pending.active_task_ids, vec![task.id]);
        assert!(pending.error.is_none());
        assert_eq!(
            store::get(&database, task.id).unwrap().execution_state,
            ExecutionState::Running
        );
        assert!(
            resolve_human_fixture(
                &database,
                &runner,
                task.id,
                QuestionAnswer::PromptUserToCompleteTask {
                    outcome: HumanOutcome::Finished,
                    response: None,
                }
            )
            .await
            .is_err()
        );
        assert_eq!(
            store::get(&database, task.id).unwrap().status,
            Status::Doing
        );
        assert_eq!(
            store::get(&database, successor.id).unwrap().status,
            Status::Todo
        );
        release.notify_one();
        wait_queue(&runner, |state| {
            state.active_task_ids.first().copied() == Some(successor.id)
        })
        .await;
        let completed = store::get(&database, task.id).unwrap();
        assert_eq!(completed.status, Status::Done);
        assert_eq!(completed.execution_state, ExecutionState::Succeeded);
        assert!(runner.state().await.playing);
        runner.shutdown().await.unwrap();
    }

    struct RetryImmediately;
    impl TaskExecutor for RetryImmediately {
        fn ready(&self) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn execute(&self, _task: Task, _cancellation: Cancellation) -> ExecutionFuture {
            Box::pin(async { ExecutionResult::retry("time limit reached") })
        }
        fn cancel(&self, _task: Task) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn close(&self) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn retry_result_returns_agentic_loop_to_todo_and_pauses() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("tasks.sqlite3");
        store::test_initialize(&database).unwrap();
        let mut loop_task = input("Keep iterating");
        loop_task.task_kind = TaskKind::AgenticLoop;
        loop_task.model = Some("provider/model".into());
        loop_task.space_id = Some("workspace".into());
        loop_task.task_config = Some(TaskConfig::AgenticLoop {
            loop_pattern: crate::types::AgenticLoopPattern::Autonomous,
            end_condition: "The artifact exists".into(),
            time_limit_minutes: 5,
            max_iterations: 10,
            poll_interval_seconds: None,
            verification_command: None,
            verification_timeout_seconds: None,
            fallback_agent: None,
            fallback_model: None,
            escalate_after_iterations: None,
        });
        let task = store::create(&database, loop_task).unwrap();
        let runner = QueueRunner::new(
            database.clone(),
            Arc::new(RetryImmediately),
            crate::usage::UsageGuard::disabled(),
        );
        runner.set_playing(true).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while runner
                .state()
                .await
                .active_task_ids
                .first()
                .copied()
                .is_some()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let task = store::get(&database, task.id).unwrap();
        assert_eq!(task.status, Status::Todo);
        assert_eq!(task.execution_state, ExecutionState::Failed);
        assert_eq!(task.execution_error.as_deref(), Some("time limit reached"));
        assert!(!runner.state().await.playing);
        runner.shutdown().await.unwrap();
    }
    #[tokio::test]
    async fn project_queues_run_concurrently_and_pause_independently() {
        struct ReleasedTask(mpsc::UnboundedSender<(Uuid, oneshot::Sender<()>)>);
        impl TaskExecutor for ReleasedTask {
            fn ready(&self) -> CloseFuture {
                Box::pin(async { Ok(()) })
            }
            fn execute(&self, task: Task, mut cancellation: Cancellation) -> ExecutionFuture {
                let (release, released) = oneshot::channel();
                self.0.send((task.id, release)).unwrap();
                Box::pin(async move {
                    tokio::select! {
                        _ = released => ExecutionResult::success(task.id.to_string()),
                        _ = cancellation.cancelled() => ExecutionResult::failure("cancelled"),
                    }
                })
            }
            fn cancel(&self, _task: Task) -> CloseFuture {
                Box::pin(async { Ok(()) })
            }
            fn close(&self) -> CloseFuture {
                Box::pin(async { Ok(()) })
            }
        }
        let directory = tempdir().unwrap();
        let database = directory.path().join("projects.sqlite3");
        store::test_initialize(&database).unwrap();
        let other = store::test_create_project(&database, "Independent".into()).unwrap();
        let first = store::create(&database, input("Default task")).unwrap();
        let second = store::create_in(&database, other.id, input("Independent task")).unwrap();
        let first_next = store::create(&database, input("Default successor")).unwrap();
        let second_next =
            store::create_in(&database, other.id, input("Independent successor")).unwrap();
        let (started, mut attempts) = mpsc::unbounded_channel();
        let queues = ProjectQueues::new(
            database.clone(),
            Arc::new(ReleasedTask(started)),
            crate::usage::UsageGuard::disabled(),
        );
        let default = queues
            .for_project(crate::types::DEFAULT_PROJECT_ID)
            .unwrap();
        let independent = queues.for_project(other.id).unwrap();

        default.set_playing(true).await.unwrap();
        independent.set_playing(true).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let left = default.state().await;
                let right = independent.state().await;
                if left.active_task_ids.first().copied() == Some(first.id)
                    && right.active_task_ids.first().copied() == Some(second.id)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let mut releases = HashMap::new();
        for _ in 0..2 {
            let (id, release) = tokio::time::timeout(Duration::from_secs(2), attempts.recv())
                .await
                .unwrap()
                .unwrap();
            releases.insert(id, release);
        }
        store::select_project(&database, other.id).unwrap();

        default.set_playing(false).await.unwrap();
        assert!(!default.state().await.playing);
        let state = independent.state().await;
        assert!(state.playing);
        assert_eq!(state.active_task_ids, vec![second.id]);

        // Completion must use the worker's owner, not the newly selected space.
        // The unpaused owner must advance even while the other effect is held.
        releases.remove(&second.id).unwrap().send(()).unwrap();
        let (id, release) = tokio::time::timeout(Duration::from_secs(2), attempts.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(id, second_next.id);
        assert_eq!(default.state().await.active_task_ids, vec![first.id]);
        release.send(()).unwrap();
        releases.remove(&first.id).unwrap().send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while default
                .state()
                .await
                .active_task_ids
                .first()
                .copied()
                .is_some()
                || independent
                    .state()
                    .await
                    .active_task_ids
                    .first()
                    .copied()
                    .is_some()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        for (owner, id) in [
            (crate::types::DEFAULT_PROJECT_ID, first.id),
            (other.id, second.id),
            (other.id, second_next.id),
        ] {
            let task = store::get_in(&database, owner, id).unwrap();
            assert_eq!(task.execution_state, ExecutionState::Succeeded);
            assert_eq!(task.execution_output, Some(id.to_string()));
        }
        assert_eq!(
            store::get(&database, first_next.id).unwrap().status,
            Status::Todo
        );
        assert!(attempts.try_recv().is_err());
        assert!(!default.state().await.playing);

        default.set_playing(true).await.unwrap();
        let (id, release) = tokio::time::timeout(Duration::from_secs(2), attempts.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(id, first_next.id);
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while default
                .state()
                .await
                .active_task_ids
                .first()
                .copied()
                .is_some()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            store::get(&database, first_next.id)
                .unwrap()
                .execution_state,
            ExecutionState::Succeeded
        );
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn afk_deletes_owned_human_cancels_question_and_deletes_queued_dialog() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("afk.sqlite3");
        store::test_initialize(&database).unwrap();
        let mut human = input("Human approval");
        human.task_kind = TaskKind::PromptUserToCompleteTask;
        let human = store::create(&database, human).unwrap();
        let mut dialog = input("Dialog");
        dialog.task_kind = TaskKind::AskUser;
        dialog.task_config = Some(TaskConfig::AskUser {
            tab_id: "tab".into(),
            agent_id: "agent".into(),
            agent_name: "Agent".into(),
        });
        let dialog = store::create(&database, dialog).unwrap();
        let first = store::create(&database, input("Independent one")).unwrap();
        let second = store::create(&database, input("Independent two")).unwrap();
        let (executor, mut attempts) = observed_executor();
        let queues = ProjectQueues::new(
            database.clone(),
            executor,
            crate::usage::UsageGuard::disabled(),
        );
        let queue = queues
            .for_project(crate::types::DEFAULT_PROJECT_ID)
            .unwrap();
        queue.set_playing(true).await.unwrap();
        let question = questions::list(&database).unwrap().questions.into_iter()
            .find(|q| matches!(q.source, QuestionSource::PromptUserToCompleteTask { task_id, .. } if task_id == human.id)).unwrap();
        queues
            .set_user_presence(UserPresence {
                mode: UserMode::Afk,
            })
            .await
            .unwrap();
        assert!(matches!(
            store::get(&database, human.id),
            Err(store::StoreError::NotFound)
        ));
        assert_eq!(
            questions::get(&database, question.id).unwrap().status,
            QuestionStatus::Cancelled
        );
        let (id, release) = next_attempt(&mut attempts).await;
        assert_eq!(id, first.id);
        release.send(()).unwrap();
        let (id, release) = next_attempt(&mut attempts).await;
        assert_eq!(id, second.id);
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while queue
                .state()
                .await
                .active_task_ids
                .first()
                .copied()
                .is_some()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(matches!(
            store::get(&database, dialog.id),
            Err(store::StoreError::NotFound)
        ));
        let snapshot = store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID).unwrap();
        assert_eq!(
            snapshot
                .afk_deletions
                .iter()
                .map(|event| (event.task.id, event.position))
                .collect::<Vec<_>>(),
            vec![(human.id, 0), (dialog.id, 0)]
        );
        assert!(snapshot.afk_deletions.iter().all(|event| {
            event.task.title == "Task deleted due to User being AFK!"
                && event.task.execution_output.is_none()
                && event.task.execution_state != ExecutionState::Succeeded
        }));
        assert!(attempts.try_recv().is_err());
        queues
            .set_user_presence(UserPresence {
                mode: UserMode::Active,
            })
            .await
            .unwrap();
        assert!(queue.state().await.active_task_ids.is_empty());
        assert_eq!(
            questions::get(&database, question.id).unwrap().status,
            QuestionStatus::Cancelled
        );
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn afk_owned_dialog_deletion_discards_racing_completion_without_sweeping_paused_queue() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("dialog-afk.sqlite3");
        store::test_initialize(&database).unwrap();
        let mut dialog = input("Owned dialog");
        dialog.task_kind = TaskKind::AskUser;
        dialog.task_config = Some(TaskConfig::AskUser {
            tab_id: "tab".into(),
            agent_id: "agent".into(),
            agent_name: "Agent".into(),
        });
        let dialog = store::create(&database, dialog).unwrap();
        let mut next = input("Not yet played prompt user to complete task");
        next.task_kind = TaskKind::PromptUserToCompleteTask;
        let next = store::create(&database, next).unwrap();
        let (executor, mut attempts) = observed_executor();
        let queues = ProjectQueues::new(
            database.clone(),
            executor.clone(),
            crate::usage::UsageGuard::disabled(),
        );
        let queue = queues
            .for_project(crate::types::DEFAULT_PROJECT_ID)
            .unwrap();
        queue.set_playing(true).await.unwrap();
        let (id, _release) = next_attempt(&mut attempts).await;
        assert_eq!(id, dialog.id);
        queue.set_playing(false).await.unwrap();
        queues
            .set_user_presence(UserPresence {
                mode: UserMode::Afk,
            })
            .await
            .unwrap();
        assert!(matches!(
            store::get(&database, dialog.id),
            Err(store::StoreError::NotFound)
        ));
        let snapshot = store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID).unwrap();
        assert_eq!(snapshot.afk_deletions.len(), 1);
        assert_eq!(snapshot.afk_deletions[0].task.id, dialog.id);
        assert!(snapshot.afk_deletions[0].task.execution_output.is_none());
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert!(!queue.state().await.playing);
        assert_eq!(store::get(&database, next.id).unwrap().status, Status::Todo);
        queues
            .set_user_presence(UserPresence {
                mode: UserMode::Active,
            })
            .await
            .unwrap();
        assert!(!queue.state().await.playing);
        assert!(attempts.try_recv().is_err());
        queues.shutdown().await.unwrap();
    }

    struct OutcomeExecutor(mpsc::UnboundedSender<(Uuid, oneshot::Sender<ExecutionResult>)>);
    impl TaskExecutor for OutcomeExecutor {
        fn provision_managed_agent(&self, _agent: ManagedAgent) -> CloseFuture {
            self.ready()
        }
        fn ready(&self) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn execute(&self, task: Task, mut cancellation: Cancellation) -> ExecutionFuture {
            let (send, receive) = oneshot::channel();
            let attempts = self.0.clone();
            Box::pin(async move {
                attempts.send((task.id, send)).unwrap();
                tokio::select! {
                    result = receive => result.unwrap(),
                    _ = cancellation.cancelled() => ExecutionResult::operational_failure("cancelled"),
                }
            })
        }
        fn cancel(&self, _: Task) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn close(&self) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
    }

    async fn engine_lane_writer(
        database: &std::path::Path,
    ) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let (locked, acquired) = oneshot::channel();
        let (unlock, release) = std::sync::mpsc::channel();
        let database = database.to_owned();
        let writer = std::thread::spawn(move || {
            let db = rusqlite::Connection::open(database).unwrap();
            db.execute_batch("BEGIN IMMEDIATE").unwrap();
            locked.send(()).unwrap();
            release.recv_timeout(Duration::from_secs(20)).unwrap();
            db.execute_batch("ROLLBACK").unwrap();
        });
        tokio::time::timeout(Duration::from_secs(2), acquired).await.unwrap().unwrap();
        (unlock, writer)
    }

    async fn engine_lane_observe_busy(runner: &QueueRunner) {
        let mut state = runner.state.clone();
        let fault = tokio::time::timeout(Duration::from_secs(14), state.wait_for(|state| {
            !state.playing && state.error.as_ref().is_some_and(|error| {
                error.contains("completion not durable") && error.contains("database is locked")
            })
        })).await.unwrap().unwrap();
        eprintln!("{}", fault.error.as_deref().unwrap());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn engine_lane_busy_completion_keeps_attempt_and_does_not_admit_successor() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("busy-completion.sqlite");
        store::test_initialize(&database).unwrap();
        let peer = independent_task(&database, "Already running peer", "owner-a");
        let source = independent_task(&database, "Source with receipt", "owner-b");
        let destination = independent_task(&database, "Must not start", "owner-a");
        let connection = judge_route(&database, source.id, destination.id);
        let (started, mut attempts) = mpsc::unbounded_channel();
        let runner = QueueRunner::new(database.clone(), Arc::new(OutcomeExecutor(started)), UsageGuard::disabled());
        runner.control_parallelism(ProjectParallelism { max_parallel_tasks: 2 }).await.unwrap();
        runner.set_playing(true).await.unwrap();
        let mut releases = HashMap::new();
        for _ in 0..2 {
            let (id, sender) = tokio::time::timeout(Duration::from_secs(2), attempts.recv()).await.unwrap().unwrap();
            assert!(releases.insert(id, sender).is_none());
        }
        let attempt = |task: Uuid| {
            rusqlite::Connection::open(&database).unwrap().query_row(
                "SELECT attempt_id FROM connection_task_attempts WHERE task_id=?1",
                [task.to_string()],
                |r| r.get::<_, String>(0),
            ).unwrap()
        };
        let source_attempt = attempt(source.id);
        let peer_attempt = attempt(peer.id);
        runner.set_playing(false).await.unwrap();
        let (unlock, writer) = engine_lane_writer(&database).await;
        releases.remove(&source.id).unwrap().send(
            ExecutionResult::success("original source output").with_subtasks(vec!["original subtask".into()])
        ).unwrap();
        engine_lane_observe_busy(&runner).await;
        assert!(runner.set_playing(true).await.unwrap_err().to_string().contains("not yet durable"));
        assert_eq!(store::get(&database, source.id).unwrap().execution_state, ExecutionState::Running);
        assert!(routing::decisions(&database).unwrap().is_empty());
        unlock.send(()).unwrap();
        writer.join().unwrap();
        wait_queue(&runner, |state| state.active_task_ids == [peer.id] && !state.playing
            && state.error.as_ref().is_some_and(|error| error.contains("completion committed")
                && error.contains("database is locked"))).await;
        let completed = store::get(&database, source.id).unwrap();
        assert_eq!(completed.execution_state, ExecutionState::Succeeded);
        assert_eq!(completed.execution_output.as_deref(), Some("original source output"));
        assert_eq!(completed.subtasks, ["original subtask"]);
        assert_eq!(attempt(source.id), source_attempt);
        let decisions = routing::decisions(&database).unwrap();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].connection_id, connection.id);
        assert_eq!(decisions[0].source_attempt_id.unwrap().to_string(), source_attempt);
        assert!(decisions[0].choice.is_none());
        let (unlock, writer) = engine_lane_writer(&database).await;
        releases.remove(&peer.id).unwrap().send(ExecutionResult::success("peer output")).unwrap();
        engine_lane_observe_busy(&runner).await;
        assert_eq!(store::get(&database, peer.id).unwrap().execution_state, ExecutionState::Running);
        unlock.send(()).unwrap();
        writer.join().unwrap();
        wait_queue(&runner, |state| state.active_task_ids.is_empty() && !state.playing
            && state.error.as_ref().is_some_and(|error| error.contains("completion committed"))).await;
        let paused = runner.set_playing(false).await.unwrap();
        assert_eq!(paused.error, runner.state().await.error, "control reply and GET must agree");
        assert_eq!(attempt(peer.id), peer_attempt);
        assert_eq!(store::get(&database, peer.id).unwrap().execution_output.as_deref(), Some("peer output"));
        assert_eq!(store::get(&database, destination.id).unwrap().status, Status::Todo);
        assert_eq!(routing::get(&database, connection.id).unwrap().traversals, 0);
        assert!(!runner.state().await.playing);
        assert!(attempts.try_recv().is_err());
        runner.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn recovering_one_receipt_preserves_other_owners_uncommitted_result() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("overlapping-receipts.sqlite");
        store::test_initialize(&database).unwrap();
        let hard = independent_task(&database, "Retained hard failure", "owner-a");
        let transient = independent_task(&database, "Transient fault", "owner-b");
        let successor = independent_task(&database, "Never admitted", "owner-b");
        let (started, mut attempts) = mpsc::unbounded_channel();
        let runner = QueueRunner::new(database.clone(), Arc::new(OutcomeExecutor(started)), UsageGuard::disabled());
        runner.control_parallelism(ProjectParallelism { max_parallel_tasks: 2 }).await.unwrap();
        runner.set_playing(true).await.unwrap();
        let mut releases = HashMap::new();
        for _ in 0..2 {
            let (id, sender) = tokio::time::timeout(Duration::from_secs(2), attempts.recv()).await.unwrap().unwrap();
            releases.insert(id, sender);
        }
        let db = rusqlite::Connection::open(&database).unwrap();
        let attempt = || db.query_row("SELECT attempt_id FROM connection_task_attempts WHERE task_id=?1",
            [transient.id.to_string()], |row| row.get::<_, String>(0)).unwrap();
        let before = attempt();
        db.execute_batch(&format!(
            "CREATE TRIGGER refuse_peer BEFORE UPDATE OF execution_state ON tasks
             WHEN NEW.id='{}' AND NEW.execution_state='succeeded'
             BEGIN SELECT RAISE(ABORT,'peer write refused'); END;",
            hard.id
        )).unwrap();
        releases.remove(&hard.id).unwrap().send(ExecutionResult::success("peer original")).unwrap();
        wait_queue(&runner, |state| state.error.as_ref().is_some_and(|error| error.contains("peer write refused"))).await;

        let (unlock, writer) = engine_lane_writer(&database).await;
        releases.remove(&transient.id).unwrap().send(ExecutionResult::success("first result")).unwrap();
        let mut observed = runner.state.clone();
        tokio::time::timeout(Duration::from_secs(14), observed.wait_for(|state| {
            state.error.as_ref().is_some_and(|error| error.contains("2 pending") && error.contains("peer write refused"))
        })).await.unwrap().unwrap();
        unlock.send(()).unwrap();
        writer.join().unwrap();
        wait_queue(&runner, |state| state.active_task_ids == [hard.id]).await;

        let state = runner.state().await;
        assert!(!state.playing);
        assert!(state.error.is_some_and(|error| error.contains("1 pending")
            && error.contains("peer write refused")));
        assert!(runner.set_playing(true).await.is_err());
        let committed = store::get(&database, transient.id).unwrap();
        assert_eq!(attempt(), before);
        assert_eq!(committed.execution_output.as_deref(), Some("first result"));
        assert_eq!(store::get(&database, hard.id).unwrap().execution_state, ExecutionState::Running);
        assert_eq!(store::get(&database, successor.id).unwrap().status, Status::Todo);
        assert!(attempts.try_recv().is_err());
        assert!(runner.shutdown().await.is_err());
    }

    #[tokio::test]
    async fn engine_lane_nonbusy_completion_error_does_not_retry_or_replace_result() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("rejected-completion.sqlite");
        store::test_initialize(&database).unwrap();
        let task = store::create(&database, input("Run once")).unwrap();
        let (started, mut attempts) = mpsc::unbounded_channel();
        let runner = QueueRunner::new(database.clone(), Arc::new(OutcomeExecutor(started)), UsageGuard::disabled());
        runner.set_playing(true).await.unwrap();
        let (_, original) = tokio::time::timeout(Duration::from_secs(2), attempts.recv()).await.unwrap().unwrap();
        let db = rusqlite::Connection::open(&database).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_completion BEFORE UPDATE OF execution_state ON tasks
             WHEN NEW.execution_state='succeeded'
             BEGIN SELECT RAISE(ABORT,'fixture refuses result'); END;"
        ).unwrap();
        original.send(ExecutionResult::success("result kept in memory")).unwrap();
        wait_queue(&runner, |state| state.error.as_ref().is_some_and(|error| {
            error.contains("completion not durable") && error.contains("fixture refuses result")
        })).await;
        db.execute_batch("DROP TRIGGER reject_completion").unwrap();
        let mut state = runner.state.clone();
        assert!(tokio::time::timeout(Duration::from_millis(600),
            state.wait_for(|s| s.active_task_ids.is_empty())
        ).await.is_err());
        assert!(runner.set_playing(true).await.unwrap_err().to_string().contains("completion is not yet durable"));
        assert_eq!(store::get(&database, task.id).unwrap().execution_state, ExecutionState::Running);
        assert!(attempts.try_recv().is_err());
        assert!(runner.shutdown().await.is_err());
    }

    struct UsageOutcomeExecutor {
        executor: OutcomeExecutor,
        finished: Arc<AtomicBool>,
    }
    impl TaskExecutor for UsageOutcomeExecutor {
        fn ready(&self) -> CloseFuture { self.executor.ready() }
        fn close(&self) -> CloseFuture { self.executor.close() }
        fn execute(&self, task: Task, cancel: Cancellation) -> ExecutionFuture {
            let next = self.executor.execute(task, cancel);
            let finished = self.finished.clone();
            Box::pin(async move {
                let result = next.await;
                finished.store(true, Ordering::Release);
                result
            })
        }
        fn cancel(&self, task: Task) -> CloseFuture { self.executor.cancel(task) }
        fn usage_wait(&self, _: Uuid) -> UsageWait {
            UsageWait {
                completed: if self.finished.load(Ordering::Acquire) { Duration::from_millis(73) } else { Duration::ZERO },
                started: None,
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 3)]
    async fn engine_lane_busy_workflow_usage_commit_never_repolls_worker() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("busy-workflow.sqlite");
        store::test_initialize(&database).unwrap();
        let (started, mut attempts) = mpsc::unbounded_channel();
        let runner = QueueRunner::new(database.clone(), Arc::new(UsageOutcomeExecutor {
            executor: OutcomeExecutor(started),
            finished: Arc::default(),
        }), UsageGuard::disabled());
        let graph = serde_json::from_value(serde_json::json!({
            "name":"Usage contention", "nodes":[
                {"id":"source","title":"Source","operation":{"type":"task","task":input("Native")},"metadata":{}},
                {"id":"next","title":"Dependent","operation":{"type":"value","value":true},"metadata":{}}
            ],
            "edges":[{"id":"edge","sources":["source"],"target":"next","join":"all","condition":null,"loop_back":false}],
            "loops":[],"max_steps":2,"time_limit_seconds":90,"metadata":{}
        })).unwrap();
        let workflow = runner.create_workflow(graph).await.unwrap();
        let run = runner.start_workflow(workflow.id, StartInput { inputs: serde_json::json!({}) }).await.unwrap();
        runner.control_workflow(run.id, Control { action: Action::Resume, node_id: None, evidence: None, revision: None }).await.unwrap();
        let (attempt_id, release) = tokio::time::timeout(Duration::from_secs(2), attempts.recv()).await.unwrap().unwrap();
        let (unlock, writer) = engine_lane_writer(&database).await;
        release.send(ExecutionResult::success(r#"{"original":true}"#)).unwrap();
        engine_lane_observe_busy(&runner).await;
        let blocked = workflow::get_run(&database, run.id).unwrap();
        assert_eq!(blocked.usage_wait_ms, 0);
        assert_eq!(blocked.attempts[0].id, attempt_id);
        assert!(blocked.attempts[0].finished_at_ms.is_none());
        unlock.send(()).unwrap();
        writer.join().unwrap();
        let persisted = tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                let persisted = runner.workflow_run(run.id).await.unwrap();
                if persisted.attempts[0].finished_at_ms.is_some() { break persisted; }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        assert!(persisted.paused);
        assert_eq!(persisted.usage_wait_ms, 73);
        assert_eq!(persisted.attempts.len(), 1);
        assert_eq!(persisted.attempts[0].id, attempt_id);
        assert_eq!(persisted.attempts[0].output, Some(serde_json::json!({"original":true})));
        assert!(attempts.try_recv().is_err());
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn engine_lane_shutdown_signals_other_project_before_first_cleanup_returns() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("project-drain.sqlite");
        store::test_initialize(&database).unwrap();
        let first = store::create(&database, input("First project")).unwrap();
        let other = store::test_create_project(&database, "Other project".into()).unwrap();
        let second = store::create_in(&database, other.id, input("Second project")).unwrap();
        let (executor, mut attempts) = observed_executor();
        let queues = ProjectQueues::new(database.clone(), executor.clone(), UsageGuard::disabled());
        let owner_a = queues.for_project(first.project_id).unwrap();
        let owner_b = queues.for_project(second.project_id).unwrap();
        owner_a.set_playing(true).await.unwrap();
        owner_b.set_playing(true).await.unwrap();
        let _first = next_attempt(&mut attempts).await;
        let _second = next_attempt(&mut attempts).await;
        let (reply, cleanup) = oneshot::channel();
        *executor.cleanup.lock().await = Some(cleanup);
        let draining = tokio::spawn({ let queues = queues.clone(); async move { queues.shutdown().await } });
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let first = store::get_in(&database, first.project_id, first.id).unwrap();
                let second = store::get_in(&database, second.project_id, second.id).unwrap();
                match (first.execution_state, second.execution_state) {
                    (ExecutionState::Running, ExecutionState::Failed)
                    | (ExecutionState::Failed, ExecutionState::Running) => break,
                    _ => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
        }).await.unwrap();
        assert!(!draining.is_finished());
        assert!(queues.for_project(other.id).is_err());
        reply.send(Err("fixture cleanup refused".into())).unwrap();
        assert!(draining.await.unwrap().is_err());
        assert_eq!(executor.cancellations.load(Ordering::SeqCst), 2);
        assert_eq!(executor.closes.load(Ordering::SeqCst), 0);
        queues.shutdown().await.unwrap();
        queues.shutdown().await.unwrap();
        assert_eq!(executor.cancellations.load(Ordering::SeqCst), 3);
        assert_eq!(executor.closes.load(Ordering::SeqCst), 1);
        for task in [first, second] {
            let stopped = store::get_in(&database, task.project_id, task.id).unwrap();
            assert_eq!(stopped.execution_state, ExecutionState::Failed);
        }
        assert!(attempts.try_recv().is_err());
    }

    #[tokio::test]
    async fn owner_lane_shutdown_does_not_credit_disappeared_actor() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("actor-failure.sqlite");
        store::test_initialize(&database).unwrap();
        let (executor, _) = observed_executor();
        let queues = ProjectQueues::new(database.clone(), executor.clone(), UsageGuard::disabled());
        // Workers have not run yet on this single-threaded runtime. Refuse
        // their initial roster read without ever delivering Shutdown.
        rusqlite::Connection::open(&database).unwrap().execute_batch("DROP TABLE managed_agents").unwrap();
        assert!(queues.shutdown().await.is_err());
        assert!(queues.shutdown().await.is_err());
        assert_eq!(executor.closes.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn parallel_failure_and_retry_do_not_consume_peer_completion() {
        for outcome in [
            ExecutionResult::operational_failure("owner failed"),
            ExecutionResult::retry("owner needs explicit retry"),
        ] {
            let directory = tempdir().unwrap();
            let database = directory.path().join("parallel-failure.sqlite3");
            store::test_initialize(&database).unwrap();
            let first = independent_task(&database, "First", "owner-a");
            let peer = independent_task(&database, "Peer", "owner-b");
            let next = independent_task(&database, "Not admitted", "owner-c");
            let retry = outcome.retry;
            let (started, mut attempts) = mpsc::unbounded_channel();
            let runner = QueueRunner::new(
                database.clone(),
                Arc::new(OutcomeExecutor(started)),
                UsageGuard::disabled(),
            );
            runner
                .control_parallelism(ProjectParallelism {
                    max_parallel_tasks: 2,
                })
                .await
                .unwrap();
            runner.set_playing(true).await.unwrap();
            let mut releases = HashMap::new();
            for _ in 0..2 {
                let (id, release) = tokio::time::timeout(Duration::from_secs(2), attempts.recv())
                    .await
                    .unwrap()
                    .unwrap();
                releases.insert(id, release);
            }
            releases.remove(&first.id).unwrap().send(outcome).unwrap();
            wait_queue(&runner, |state| {
                !state.playing && state.active_task_ids == vec![peer.id]
            })
            .await;
            releases
                .remove(&peer.id)
                .unwrap()
                .send(ExecutionResult::success("peer completed"))
                .unwrap();
            wait_queue(&runner, |state| state.active_task_ids.is_empty()).await;
            let completed = store::get(&database, peer.id).unwrap();
            assert_eq!(completed.execution_state, ExecutionState::Succeeded);
            assert_eq!(
                completed.execution_output.as_deref(),
                Some("peer completed")
            );
            assert_eq!(
                store::get(&database, first.id).unwrap().status,
                if retry { Status::Todo } else { Status::Doing }
            );
            assert_eq!(
                store::get(&database, next.id).unwrap().execution_state,
                ExecutionState::Idle
            );
            assert!(attempts.try_recv().is_err());
            runner.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn parallel_cross_agent_selection_waits_for_drain_and_preserves_unrelated_fifo_lane() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("parallel-routing.sqlite3");
        store::test_initialize(&database).unwrap();
        let earlier = independent_task(&database, "Earlier independent owner", "owner-a");
        let source = independent_task(&database, "Conditional source", "owner-b");
        let unrelated = independent_task(&database, "Unrelated FIFO lane", "owner-c");
        let target = independent_task(&database, "Selected target", "owner-d");
        store::update(
            &database,
            target.id,
            serde_json::from_value(serde_json::json!({
                "title":target.title, "trigger_mode":"connection_only",
            }))
            .unwrap(),
        )
        .unwrap();
        let connection = judge_route(&database, source.id, target.id);
        let (started, mut attempts) = mpsc::unbounded_channel();
        let runner = QueueRunner::new(
            database.clone(),
            Arc::new(OutcomeExecutor(started)),
            UsageGuard::disabled(),
        );
        runner
            .control_parallelism(ProjectParallelism {
                max_parallel_tasks: 3,
            })
            .await
            .unwrap();
        runner.set_playing(true).await.unwrap();
        let mut releases = HashMap::new();
        for _ in 0..2 {
            let (id, release) = tokio::time::timeout(Duration::from_secs(2), attempts.recv())
                .await
                .unwrap()
                .unwrap();
            releases.insert(id, release);
        }
        assert_eq!(
            runner.state().await.active_task_ids,
            vec![earlier.id, source.id]
        );
        assert!(attempts.try_recv().is_err());
        releases
            .remove(&source.id)
            .unwrap()
            .send(ExecutionResult::success("source completed"))
            .unwrap();
        wait_queue(&runner, |state| state.active_task_ids == vec![earlier.id]).await;
        let decision = routing::decisions(&database).unwrap().pop().unwrap();
        assert_eq!(decision.status, "evaluating");
        assert!(attempts.try_recv().is_err());
        assert_eq!(
            store::get(&database, unrelated.id).unwrap().execution_state,
            ExecutionState::Idle
        );
        releases
            .remove(&earlier.id)
            .unwrap()
            .send(ExecutionResult::success("earlier completed"))
            .unwrap();
        let (decision_id, evaluate) = tokio::time::timeout(Duration::from_secs(2), attempts.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(decision_id, decision.id);
        assert!(runner.state().await.active_task_ids.is_empty());
        runner
            .control_parallelism(ProjectParallelism {
                max_parallel_tasks: 2,
            })
            .await
            .unwrap();
        assert!(
            attempts.try_recv().is_err(),
            "changing the cap cannot bypass exclusive routing"
        );
        evaluate
            .send(ExecutionResult::success(
                serde_json::json!({
                    "choice": connection.configuration.options[0].id.to_string()
                })
                .to_string(),
            ))
            .unwrap();
        let (id, complete) = tokio::time::timeout(Duration::from_secs(2), attempts.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(id, target.id);
        let (unrelated_id, finish_unrelated) =
            tokio::time::timeout(Duration::from_secs(2), attempts.recv())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(unrelated_id, unrelated.id);
        finish_unrelated
            .send(ExecutionResult::success("unrelated lane completed"))
            .unwrap();
        complete
            .send(ExecutionResult::success("target completed"))
            .unwrap();
        wait_queue(&runner, |state| state.active_task_ids.is_empty()).await;
        runner.set_playing(true).await.unwrap();
        assert!(attempts.try_recv().is_err());
        assert_eq!(
            store::get(&database, unrelated.id).unwrap().execution_state,
            ExecutionState::Succeeded
        );
        assert_eq!(routing::decisions(&database).unwrap().len(), 1);
        assert_eq!(
            routing::get(&database, connection.id).unwrap().traversals,
            1
        );
        runner.shutdown().await.unwrap();
    }

    struct CompletionAuthorityExecutor {
        attempts: mpsc::UnboundedSender<(Task, oneshot::Sender<ExecutionResult>)>,
        progress: LoopProgress,
        progress_visible: std::sync::atomic::AtomicBool,
    }

    impl TaskExecutor for CompletionAuthorityExecutor {
        fn ready(&self) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn execute(&self, task: Task, _cancellation: Cancellation) -> ExecutionFuture {
            let (send, receive) = oneshot::channel();
            self.attempts.send((task, send)).unwrap();
            Box::pin(async move { receive.await.unwrap() })
        }
        fn cancel(&self, _task: Task) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn close(&self) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn loop_progress_snapshot(&self, _task: Uuid) -> Option<LoopProgress> {
            self.progress_visible
                .load(std::sync::atomic::Ordering::SeqCst)
                .then_some(self.progress)
        }
        fn clear_task(&self, _task: Uuid, _expected_attempt: Option<Uuid>) {
            self.progress_visible
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn stale_completion_pauses_without_clearing_routing_or_deferring_a_new_claim() {
        for result in [
            ExecutionResult::success("stale success"),
            ExecutionResult::failure("stale AFK failure"),
        ] {
            let directory = tempdir().unwrap();
            let database = directory.path().join("completion-authority.sqlite3");
            store::test_initialize(&database).unwrap();
            let source = store::create(&database, input("Reclaimed")).unwrap();
            let next = store::create(&database, input("Not admitted")).unwrap();
            judge_route(&database, source.id, next.id);
            presence::set(
                &database,
                UserPresence {
                    mode: UserMode::Afk,
                },
            )
            .unwrap();
            let (send, mut attempts) = mpsc::unbounded_channel();
            let progress = LoopProgress {
                iteration: 7,
                elapsed_ms: 250,
            };
            let executor = Arc::new(CompletionAuthorityExecutor {
                attempts: send,
                progress,
                progress_visible: std::sync::atomic::AtomicBool::new(true),
            });
            let queue = QueueRunner::new(database.clone(), executor, UsageGuard::disabled());
            queue.set_playing(true).await.unwrap();
            let (old, finish) = tokio::time::timeout(Duration::from_secs(2), attempts.recv())
                .await
                .unwrap()
                .unwrap();
            store::cancel_execution(
                &database,
                old.id,
                old.execution_attempt.unwrap(),
                "Reclaim for a new attempt",
            )
            .unwrap();
            let current = store::claim_task(&database, true).unwrap().unwrap();
            assert_ne!(old.execution_attempt, current.execution_attempt);
            let before = store::snapshot_in(&database, source.project_id).unwrap();
            finish.send(result).unwrap();
            wait_queue(&queue, |state| !state.playing && state.error.is_some()).await;
            assert_eq!(
                store::snapshot_in(&database, source.project_id).unwrap(),
                before
            );
            assert_eq!(queue.loop_progress_snapshot(source.id), Some(progress));
            assert!(
                routing::decisions_in(&database, source.project_id)
                    .unwrap()
                    .is_empty()
            );
            assert!(attempts.try_recv().is_err());
            queue.shutdown().await.unwrap();
            assert_eq!(
                store::get(&database, current.id).unwrap().execution_state,
                ExecutionState::Running
            );
        }
    }

    #[tokio::test]
    async fn afk_continues_task_failure_once_but_not_critical_budget_or_explicit_pause() {
        for (result, pause, continues) in [
            (ExecutionResult::failure("task failed"), false, true),
            (
                ExecutionResult::operational_failure("provider unavailable"),
                false,
                false,
            ),
            (
                ExecutionResult::retry("iteration budget exhausted"),
                false,
                false,
            ),
            (
                ExecutionResult::failure("task failed while paused"),
                true,
                false,
            ),
        ] {
            let directory = tempdir().unwrap();
            let database = directory.path().join("failures.sqlite3");
            store::test_initialize(&database).unwrap();
            let first = store::create(&database, input("First")).unwrap();
            let mut human = input("Human boundary after failure");
            human.task_kind = TaskKind::PromptUserToCompleteTask;
            let human = store::create(&database, human).unwrap();
            let next = store::create(&database, input("Independent next")).unwrap();
            let (send, mut attempts) = mpsc::unbounded_channel();
            let queues = ProjectQueues::new(
                database.clone(),
                Arc::new(OutcomeExecutor(send)),
                crate::usage::UsageGuard::disabled(),
            );
            let queue = queues
                .for_project(crate::types::DEFAULT_PROJECT_ID)
                .unwrap();
            queues
                .set_user_presence(UserPresence {
                    mode: UserMode::Afk,
                })
                .await
                .unwrap();
            queue.set_playing(true).await.unwrap();
            let (id, finish) = attempts.recv().await.unwrap();
            assert_eq!(id, first.id);
            if pause {
                queue.set_playing(false).await.unwrap();
            }
            finish.send(result).unwrap();
            if continues {
                let (id, finish) = tokio::time::timeout(Duration::from_secs(2), attempts.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(id, next.id);
                finish.send(ExecutionResult::success("done")).unwrap();
            }
            tokio::time::timeout(Duration::from_secs(2), async {
                while queue
                    .state()
                    .await
                    .active_task_ids
                    .first()
                    .copied()
                    .is_some()
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(
                store::get(&database, first.id).unwrap().execution_state,
                ExecutionState::Failed
            );
            assert_eq!(
                store::get(&database, next.id).unwrap().status,
                if continues {
                    Status::Done
                } else {
                    Status::Todo
                }
            );
            let snapshot = store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID).unwrap();
            if continues {
                assert!(matches!(
                    store::get(&database, human.id),
                    Err(store::StoreError::NotFound)
                ));
                assert_eq!(snapshot.afk_deletions[0].task.id, human.id);
            } else {
                assert_eq!(store::get(&database, human.id).unwrap(), human);
                assert!(snapshot.afk_deletions.is_empty());
            }
            assert_eq!(queue.state().await.playing, continues);
            assert!(
                attempts.try_recv().is_err(),
                "failed task must not immediately retry"
            );
            queues.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn concurrent_global_updates_converge_all_projects_without_autoplay() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("global-presence.sqlite3");
        store::test_initialize(&database).unwrap();
        let other = store::test_create_project(&database, "Other".into()).unwrap();
        let (executor, _attempts) = observed_executor();
        let queues = ProjectQueues::new(
            database.clone(),
            executor,
            crate::usage::UsageGuard::disabled(),
        );
        let (a, b) = tokio::join!(
            queues.set_user_presence(UserPresence {
                mode: UserMode::Afk
            }),
            queues.set_user_presence(UserPresence {
                mode: UserMode::Active
            }),
        );
        a.unwrap();
        b.unwrap();
        let persisted = presence::get(&database).unwrap();
        for project in [crate::types::DEFAULT_PROJECT_ID, other.id] {
            let state = queues.for_project(project).unwrap().state().await;
            assert_eq!(state.user_presence, persisted);
            assert!(!state.playing);
        }
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn afk_deletes_queued_humans_only_at_an_unpaused_unblocked_execution_boundary() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("afk-boundary.sqlite3");
        store::test_initialize(&database).unwrap();
        let first = store::create(&database, input("First")).unwrap();
        let mut human = input("Do not sweep while queued");
        human.task_kind = TaskKind::PromptUserToCompleteTask;
        let human = store::create(&database, human).unwrap();
        let next = store::create(&database, input("Independent successor")).unwrap();
        let (usage, receiver) = watch::channel(crate::usage::UsageStatus::default());
        let (executor, mut attempts) = observed_executor();
        let queues = ProjectQueues::new(
            database.clone(),
            executor,
            UsageGuard::from_receiver(receiver),
        );
        let queue = queues
            .for_project(crate::types::DEFAULT_PROJECT_ID)
            .unwrap();
        let before = store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID).unwrap();
        queues
            .set_user_presence(UserPresence {
                mode: UserMode::Afk,
            })
            .await
            .unwrap();
        assert_eq!(
            store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID).unwrap(),
            before
        );
        queue.set_playing(true).await.unwrap();
        let (id, release) = next_attempt(&mut attempts).await;
        assert_eq!(id, first.id);
        assert_eq!(store::get(&database, human.id).unwrap(), human);
        queue.set_playing(false).await.unwrap();
        release.send(()).unwrap();
        wait_queue(&queue, |state| state.active_task_ids.is_empty()).await;
        assert_eq!(store::get(&database, human.id).unwrap(), human);
        usage.send_modify(|status| status.paused = true);
        wait_queue(&queue, |state| state.usage.paused).await;
        queue.set_playing(true).await.unwrap();
        assert_eq!(store::get(&database, human.id).unwrap(), human);
        assert!(
            store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID)
                .unwrap()
                .afk_deletions
                .is_empty()
        );
        usage.send_modify(|status| status.paused = false);
        let (id, _release) = next_attempt(&mut attempts).await;
        assert_eq!(id, next.id);
        let snapshot = store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID).unwrap();
        assert_eq!(
            snapshot
                .tasks
                .iter()
                .map(|task| task.id)
                .collect::<Vec<_>>(),
            vec![first.id, next.id]
        );
        assert_eq!(snapshot.afk_deletions[0].task.id, human.id);
        assert_eq!(snapshot.afk_deletions[0].position, 1);
        assert!(questions::list(&database).unwrap().questions.is_empty());
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn afk_explicit_start_reports_deletion_only_after_authorization_and_usage_checks() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("afk-direct.sqlite3");
        store::test_initialize(&database).unwrap();
        let mut human = input("Direct start");
        human.task_kind = TaskKind::PromptUserToCompleteTask;
        let human = store::create(&database, human).unwrap();
        let next = store::create(&database, input("Next")).unwrap();
        let (usage, receiver) = watch::channel(crate::usage::UsageStatus::default());
        let (executor, mut attempts) = observed_executor();
        let queues = ProjectQueues::new(
            database.clone(),
            executor.clone(),
            UsageGuard::from_receiver(receiver),
        );
        let queue = queues
            .for_project(crate::types::DEFAULT_PROJECT_ID)
            .unwrap();
        queues
            .set_user_presence(UserPresence {
                mode: UserMode::Afk,
            })
            .await
            .unwrap();
        usage.send_modify(|status| status.paused = true);
        wait_queue(&queue, |state| state.usage.paused).await;
        assert!(queue.set_status(human.id, Status::Doing).await.is_err());
        assert_eq!(store::get(&database, human.id).unwrap(), human);
        usage.send_modify(|status| status.paused = false);
        wait_queue(&queue, |state| !state.usage.paused).await;
        executor
            .unavailable
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(queue.set_status(human.id, Status::Doing).await.is_err());
        assert_eq!(store::get(&database, human.id).unwrap(), human);
        assert!(
            store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID)
                .unwrap()
                .afk_deletions
                .is_empty()
        );
        executor
            .unavailable
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let TaskStatusResult::Deleted { deleted } =
            queue.set_status(human.id, Status::Doing).await.unwrap()
        else {
            panic!("AFK execution returned a live prompt user to complete task")
        };
        assert_eq!(deleted.task.id, human.id);
        assert_eq!(
            store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID)
                .unwrap()
                .afk_deletions,
            vec![deleted]
        );
        let (id, _release) = next_attempt(&mut attempts).await;
        assert_eq!(id, next.id);
        assert!(questions::list(&database).unwrap().questions.is_empty());
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn afk_explicit_start_deletion_resumes_interrupted_task_before_earlier_todo() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("afk-preempt-order.sqlite3");
        store::test_initialize(&database).unwrap();
        let earlier = store::create(&database, input("Earlier Todo")).unwrap();
        let done = store::create(&database, input("Already Done")).unwrap();
        store::set_status(&database, done.id, Status::Done).unwrap();
        let previous = store::create(&database, input("Active behind Todo")).unwrap();
        let remaining = store::create(&database, input("Remaining Todo")).unwrap();
        let mut human = input("Explicit human start");
        human.task_kind = TaskKind::PromptUserToCompleteTask;
        let human = store::create(&database, human).unwrap();
        store::set_status(&database, previous.id, Status::Doing).unwrap();
        let (executor, mut attempts) = observed_executor();
        let queues = ProjectQueues::new(database.clone(), executor.clone(), UsageGuard::disabled());
        let queue = queues
            .for_project(crate::types::DEFAULT_PROJECT_ID)
            .unwrap();
        queue.set_playing(true).await.unwrap();
        let (id, _interrupted_release) = next_attempt(&mut attempts).await;
        assert_eq!(id, previous.id);
        queues
            .set_user_presence(UserPresence {
                mode: UserMode::Afk,
            })
            .await
            .unwrap();

        let TaskStatusResult::Deleted { deleted } =
            queue.set_status(human.id, Status::Doing).await.unwrap()
        else {
            panic!("AFK explicit start retained the human task")
        };
        assert_eq!(deleted.task.id, human.id);
        let snapshot = store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID).unwrap();
        assert_eq!(
            snapshot
                .tasks
                .iter()
                .map(|task| task.id)
                .collect::<Vec<_>>(),
            vec![previous.id, earlier.id, done.id, remaining.id]
        );
        assert_eq!(deleted.position, 0);
        assert_eq!(snapshot.afk_deletions, vec![deleted]);
        let resumed = store::get(&database, previous.id).unwrap();
        assert_eq!(resumed.status, Status::Doing);
        assert_eq!(resumed.execution_state, ExecutionState::Running);
        assert!(resumed.execution_output.is_none());
        assert_eq!(queue.state().await.active_task_ids, vec![previous.id]);
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        for expected in [previous.id, earlier.id, remaining.id] {
            let (id, release) = next_attempt(&mut attempts).await;
            assert_eq!(id, expected);
            release.send(()).unwrap();
        }
        wait_queue(&queue, |state| state.active_task_ids.is_empty()).await;
        assert!(questions::list(&database).unwrap().questions.is_empty());
        assert!(attempts.try_recv().is_err());
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn afk_explicit_start_deletion_clears_active_identity_without_eligible_successor() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("afk-preempt-no-successor.sqlite3");
        store::test_initialize(&database).unwrap();
        let previous = store::create(&database, input("Connected active task")).unwrap();
        let mut human = input("Connected human target");
        human.task_kind = TaskKind::PromptUserToCompleteTask;
        let human = store::create(&database, human).unwrap();
        let connection = routing::save_in(
            &database,
            crate::types::DEFAULT_PROJECT_ID,
            None,
            routing::SaveBody {
                expected_revision: None,
                configuration: routing::Configuration {
                    composition: None,
                    source: routing::BoardRef::Task {
                        task_id: previous.id,
                    },
                    kind: routing::Kind::Human,
                    description: "Choose whether to continue to the human task".into(),
                    model: None,
                    space_id: None,
                    human_message_mode: routing::HumanMessageMode::Written,
                    normal_label: None,
                    options: vec![routing::Choice {
                        id: Uuid::new_v4(),
                        target: routing::BoardRef::Task { task_id: human.id },
                        label: "Human review".into(),
                        condition: None,
                    }],
                    max_traversals: 1,
                    timeout_seconds: 10,
                    code: None,
                },
                generation_id: None,
                approve_code: false,
                replay_native_tasks: false,
            },
        )
        .unwrap();
        let (executor, mut attempts) = observed_executor();
        let queues = ProjectQueues::new(database.clone(), executor.clone(), UsageGuard::disabled());
        let queue = queues
            .for_project(crate::types::DEFAULT_PROJECT_ID)
            .unwrap();
        queue.set_playing(true).await.unwrap();
        let (id, _interrupted_release) = next_attempt(&mut attempts).await;
        assert_eq!(id, previous.id);
        queues
            .set_user_presence(UserPresence {
                mode: UserMode::Afk,
            })
            .await
            .unwrap();

        let TaskStatusResult::Deleted { deleted } =
            queue.set_status(human.id, Status::Doing).await.unwrap()
        else {
            panic!("AFK explicit start retained the human task")
        };
        assert_eq!(deleted.task.id, human.id);
        let state = queue.state().await;
        assert!(state.active_task_ids.is_empty());
        assert!(state.error.is_none());
        let interrupted = store::get(&database, previous.id).unwrap();
        assert_eq!(interrupted.status, Status::Todo);
        assert_eq!(interrupted.execution_state, ExecutionState::Idle);
        assert!(interrupted.execution_output.is_none());
        assert!(interrupted.execution_error.is_none());
        assert!(matches!(
            store::get(&database, human.id),
            Err(store::StoreError::NotFound)
        ));
        let decisions = routing::decisions_in(&database, crate::types::DEFAULT_PROJECT_ID).unwrap();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].connection_id, connection.id);
        assert_eq!(decisions[0].status, "cancelled");
        assert!(decisions[0].choice.is_none());
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert!(attempts.try_recv().is_err());
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn afk_owned_dialog_waits_for_external_cleanup_before_deletion_commit() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("afk-cleanup-boundary.sqlite3");
        store::test_initialize(&database).unwrap();
        let other = store::test_create_project(&database, "Other".into()).unwrap();
        let mut dialog = input("Owned dialog");
        dialog.task_kind = TaskKind::AskUser;
        dialog.task_config = Some(TaskConfig::AskUser {
            tab_id: "tab".into(),
            agent_id: "agent".into(),
            agent_name: "Agent".into(),
        });
        let dialog = store::create(&database, dialog).unwrap();
        let next = store::create(&database, input("Successor")).unwrap();
        let (executor, mut attempts) = observed_executor();
        let (finish_cleanup, cleanup) = oneshot::channel();
        *executor.cleanup.lock().await = Some(cleanup);
        let queues = ProjectQueues::new(database.clone(), executor.clone(), UsageGuard::disabled());
        let queue = queues
            .for_project(crate::types::DEFAULT_PROJECT_ID)
            .unwrap();
        queue.set_playing(true).await.unwrap();
        let (id, _release) = next_attempt(&mut attempts).await;
        assert_eq!(id, dialog.id);
        let transition = {
            let queues = queues.clone();
            tokio::spawn(async move {
                queues
                    .set_user_presence(UserPresence {
                        mode: UserMode::Afk,
                    })
                    .await
            })
        };
        tokio::time::timeout(Duration::from_secs(2), executor.cleanup_started.notified())
            .await
            .unwrap();
        let other_queue = queues.for_project(other.id).unwrap();
        wait_queue(&other_queue, |state| {
            state.user_presence.mode == UserMode::Afk
        })
        .await;
        assert!(!transition.is_finished());
        let snapshot = store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID).unwrap();
        assert!(snapshot.afk_deletions.is_empty());
        assert_eq!(snapshot.tasks[0].execution_state, ExecutionState::Running);
        assert_eq!(store::get(&database, next.id).unwrap().status, Status::Todo);
        assert!(attempts.try_recv().is_err());
        finish_cleanup.send(Ok(())).unwrap();
        transition.await.unwrap().unwrap();
        let (id, _release) = next_attempt(&mut attempts).await;
        assert_eq!(id, next.id);
        assert!(matches!(
            store::get(&database, dialog.id),
            Err(store::StoreError::NotFound)
        ));
        assert_eq!(
            store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID)
                .unwrap()
                .afk_deletions[0]
                .task
                .id,
            dialog.id
        );
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn afk_deletion_cleanup_failure_retains_claim_and_pauses_every_successor() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("afk-cleanup.sqlite3");
        store::test_initialize(&database).unwrap();
        let mut dialog = input("Owned dialog");
        dialog.task_kind = TaskKind::AskUser;
        dialog.task_config = Some(TaskConfig::AskUser {
            tab_id: "tab".into(),
            agent_id: "agent".into(),
            agent_name: "Agent".into(),
        });
        let dialog = store::create(&database, dialog).unwrap();
        let next = store::create(&database, input("Must not start")).unwrap();
        let (executor, mut attempts) = observed_executor();
        let (finish_cleanup, cleanup) = oneshot::channel();
        *executor.cleanup.lock().await = Some(cleanup);
        finish_cleanup
            .send(Err("Ownership could not be confirmed".into()))
            .unwrap();
        let queues = ProjectQueues::new(
            database.clone(),
            executor,
            crate::usage::UsageGuard::disabled(),
        );
        let queue = queues
            .for_project(crate::types::DEFAULT_PROJECT_ID)
            .unwrap();
        queue.set_playing(true).await.unwrap();
        let (_, _release) = next_attempt(&mut attempts).await;
        // A repeated notification must not retry failed cleanup after the
        // first ownership boundary has already observed the durable mode.
        presence::set(
            &database,
            UserPresence {
                mode: UserMode::Afk,
            },
        )
        .unwrap();
        assert!(queue.request(Request::PresenceChanged).await.is_err());
        assert!(
            queues
                .set_user_presence(UserPresence {
                    mode: UserMode::Afk
                })
                .await
                .is_err()
        );
        assert_eq!(presence::get(&database).unwrap().mode, UserMode::Afk);
        let state = queue.state().await;
        assert!(!state.playing);
        assert_eq!(state.active_task_ids, vec![dialog.id]);
        assert_eq!(
            store::get(&database, dialog.id).unwrap().execution_state,
            ExecutionState::Running
        );
        assert_eq!(store::get(&database, next.id).unwrap().status, Status::Todo);
        assert!(
            store::snapshot_in(&database, crate::types::DEFAULT_PROJECT_ID)
                .unwrap()
                .afk_deletions
                .is_empty()
        );
        assert!(attempts.try_recv().is_err());
        queues.shutdown().await.unwrap();
    }

    /// Models the executor's live dispatch pause gate, not just queue claims.
    struct MaintenanceExecutor {
        attempts: mpsc::UnboundedSender<Attempt>,
        pause: watch::Sender<bool>,
        provision_gate: Arc<Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>>,
    }

    impl TaskExecutor for MaintenanceExecutor {
        fn ready(&self) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn provision(&self, _task: Task) -> CloseFuture {
            let gate = self.provision_gate.clone();
            Box::pin(async move {
                if let Some((started, finish)) = gate.lock().await.take() {
                    started.send(()).unwrap();
                    finish.await.unwrap();
                }
                Ok(())
            })
        }
        fn execute(&self, task: Task, mut cancellation: Cancellation) -> ExecutionFuture {
            let mut pause = self.pause.subscribe();
            let attempts = self.attempts.clone();
            Box::pin(async move {
                let (finish, completed) = oneshot::channel();
                // Report only once this actual executor future has begun.
                attempts.send((task.id, finish)).unwrap();
                tokio::select! {
                    _ = async {
                        completed.await.unwrap();
                        pause.wait_for(|paused| !paused).await.unwrap();
                    } => ExecutionResult::success("completed without interruption"),
                    _ = cancellation.cancelled() => ExecutionResult::failure("unexpected cancellation"),
                }
            })
        }
        fn set_dispatch_paused(&self, _project: Uuid, paused: bool) {
            self.pause.send_replace(paused);
        }
        fn dispatch_paused(&self, _project: Uuid) -> bool {
            *self.pause.borrow()
        }
        fn cancel(&self, _task: Task) -> CloseFuture {
            panic!("Maintenance must not cancel owned turns")
        }
        fn close(&self) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
    }

    fn maintenance_executor() -> (Arc<MaintenanceExecutor>, mpsc::UnboundedReceiver<Attempt>) {
        let (attempts, receiver) = mpsc::unbounded_channel();
        (
            Arc::new(MaintenanceExecutor {
                attempts,
                pause: watch::channel(false).0,
                provision_gate: Arc::new(Mutex::new(None)),
            }),
            receiver,
        )
    }

    #[tokio::test]
    async fn maintenance_drains_active_turn_without_pausing_and_survives_actor_reopen() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("maintenance-drain.sqlite3");
        store::test_initialize(&database).unwrap();
        let first = store::create(&database, input("Active")).unwrap();
        let next = store::create(&database, input("Successor")).unwrap();
        let paused_project = store::test_create_project(&database, "Paused".into()).unwrap();
        let paused_task =
            store::create_in(&database, paused_project.id, input("Stay paused")).unwrap();
        let (executor, mut attempts) = maintenance_executor();
        let queues = ProjectQueues::new(database.clone(), executor, UsageGuard::disabled());
        let queue = queues.for_project(first.project_id).unwrap();
        let paused = queues.for_project(paused_project.id).unwrap();
        queue.set_playing(true).await.unwrap();
        let (id, complete) = next_attempt(&mut attempts).await;
        assert_eq!(id, first.id);

        let owner = Uuid::new_v4();
        let held = queues.acquire_maintenance(owner).await.unwrap();
        assert_eq!(queues.acquire_maintenance(owner).await.unwrap(), held);
        assert_eq!(queue.state().await.maintenance, held);
        assert_eq!(paused.state().await.maintenance, held);
        assert!(queue.state().await.playing);
        assert!(!paused.state().await.playing);
        assert!(matches!(
            queues.release_maintenance(Uuid::new_v4()).await,
            Err(QueueError::Maintenance(MaintenanceError::Conflict(_)))
        ));
        assert!(matches!(
            queues.acquire_maintenance(Uuid::new_v4()).await,
            Err(QueueError::Maintenance(MaintenanceError::Conflict(_)))
        ));
        assert_eq!(queues.maintenance_state().unwrap(), held);
        assert!(matches!(
            queue.set_status(next.id, Status::Doing).await,
            Err(QueueError::Maintenance(MaintenanceError::Conflict(_)))
        ));
        assert_eq!(queue.state().await.active_task_ids, vec![first.id]);

        complete.send(()).unwrap();
        wait_queue(&queue, |state| state.active_task_ids.is_empty()).await;
        assert_eq!(
            store::get(&database, first.id).unwrap().execution_state,
            ExecutionState::Succeeded
        );
        assert_eq!(store::get(&database, next.id).unwrap(), next);
        assert!(attempts.try_recv().is_err());
        assert!(queue.state().await.playing);

        // Actors born after acquire must see the same admission authority.
        let fresh = store::test_create_project(&database, "Created under hold".into()).unwrap();
        let fresh_queue = queues.for_project(fresh.id).unwrap();
        assert_eq!(fresh_queue.state().await.maintenance, held);
        queues.shutdown().await.unwrap();
        store::test_initialize(&database).unwrap();

        let (executor, mut attempts) = maintenance_executor();
        let reopened = ProjectQueues::new(database.clone(), executor, UsageGuard::disabled());
        let queue = reopened.for_project(first.project_id).unwrap();
        let paused = reopened.for_project(paused_project.id).unwrap();
        assert_eq!(reopened.acquire_maintenance(owner).await.unwrap(), held);
        assert_eq!(queue.state().await.maintenance, held);
        assert!(!queue.state().await.playing);
        queue.set_playing(true).await.unwrap();
        assert!(queue.state().await.active_task_ids.is_empty());
        assert!(attempts.try_recv().is_err());

        assert_eq!(
            reopened.release_maintenance(owner).await.unwrap(),
            MaintenanceState::default()
        );
        let (id, complete) = next_attempt(&mut attempts).await;
        assert_eq!(id, next.id);
        assert!(!paused.state().await.playing);
        assert_eq!(
            paused.state().await.maintenance,
            MaintenanceState::default()
        );
        assert_eq!(
            store::get_in(&database, paused_project.id, paused_task.id).unwrap(),
            paused_task
        );
        complete.send(()).unwrap();
        wait_queue(&queue, |state| state.active_task_ids.is_empty()).await;
        assert!(attempts.try_recv().is_err());
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn maintenance_acknowledgement_fences_admitted_actor_requests() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("maintenance-fence.sqlite3");
        store::test_initialize(&database).unwrap();
        let (executor, mut attempts) = maintenance_executor();
        let queues = ProjectQueues::new(database.clone(), executor.clone(), UsageGuard::disabled());
        let queue = queues
            .for_project(crate::types::DEFAULT_PROJECT_ID)
            .unwrap();
        // Fence startup before installing the deliberate provision stall.
        queue.workflows().await.unwrap();
        let (started, provision_started) = oneshot::channel();
        let (finish, provisioning) = oneshot::channel();
        *executor.provision_gate.lock().await = Some((started, provisioning));
        let create = tokio::spawn({
            let queue = queue.clone();
            let herdr = Herdr::new(directory.path().to_owned());
            async move {
                queue
                    .create(input("Admitted before maintenance"), herdr)
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(2), provision_started)
            .await
            .unwrap()
            .unwrap();
        let owner = Uuid::new_v4();
        let acquire = tokio::spawn({
            let queues = queues.clone();
            async move { queues.acquire_maintenance(owner).await }
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while queues.maintenance_state().unwrap().operation_id != Some(owner) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            !acquire.is_finished(),
            "Durable write alone must not acknowledge acquire"
        );
        finish.send(()).unwrap();
        let task = create.await.unwrap().unwrap();
        let held = acquire.await.unwrap().unwrap();
        assert_eq!(store::get(&database, task.id).unwrap(), task);
        assert_eq!(queue.state().await.maintenance, held);
        assert!(!queue.state().await.playing);
        assert!(attempts.try_recv().is_err());
        queues.release_maintenance(owner).await.unwrap();
        assert!(attempts.try_recv().is_err());
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn maintenance_rejects_explicit_workflow_list_and_generation_admissions() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("maintenance-admissions.sqlite3");
        store::test_initialize(&database).unwrap();
        let source = store::create(&database, input("Source")).unwrap();
        let target = store::create(&database, input("Target")).unwrap();
        let connection = judge_route(&database, source.id, target.id);
        let (executor, mut attempts) = observed_executor();
        let queues = ProjectQueues::new(database.clone(), executor, UsageGuard::disabled());
        let queue = queues.for_project(source.project_id).unwrap();
        let definition = queue.create_workflow(serde_json::from_value(serde_json::json!({
            "name":"Held workflow",
            "nodes":[{"id":"review","title":"Review","operation":{"type":"manual","prompt":"Review"},"metadata":{}}],
            "edges":[],"loops":[],"max_steps":10,"time_limit_seconds":60,"metadata":{}
        })).unwrap()).await.unwrap();
        let run = queue
            .start_workflow(
                definition.id,
                StartInput {
                    inputs: serde_json::json!({}),
                },
            )
            .await
            .unwrap();
        let owner = Uuid::new_v4();
        queues.acquire_maintenance(owner).await.unwrap();

        assert!(matches!(
            queue
                .start_workflow(
                    definition.id,
                    StartInput {
                        inputs: serde_json::json!({})
                    }
                )
                .await,
            Err(QueueError::Maintenance(MaintenanceError::Conflict(_)))
        ));
        for action in [Action::Resume, Action::Step] {
            assert!(matches!(
                queue
                    .control_workflow(
                        run.id,
                        Control {
                            action,
                            node_id: None,
                            evidence: None,
                            revision: None
                        }
                    )
                    .await,
                Err(QueueError::Maintenance(MaintenanceError::Conflict(_)))
            ));
        }
        assert!(matches!(
            queue.generate_connection(connection.configuration).await,
            Err(QueueError::Maintenance(MaintenanceError::Conflict(_)))
        ));
        assert!(matches!(
            queue.generate_list(
                serde_json::from_value(serde_json::json!({"title":"List","description":"New work","model":"provider/model"})).unwrap(),
                Herdr::new(directory.path().to_owned())
            ).await,
            Err(QueueError::Maintenance(MaintenanceError::Conflict(_)))
        ));
        assert!(matches!(
            queue.set_status(source.id, Status::Doing).await,
            Err(QueueError::Maintenance(MaintenanceError::Conflict(_)))
        ));
        assert!(matches!(
            store::set_status(&database, source.id, Status::Doing),
            Err(store::StoreError::Conflict(_))
        ));
        assert!(store::claim_task(&database, true).unwrap().is_none());
        assert_eq!(
            serde_json::to_value(queue.workflow_run(run.id).await.unwrap()).unwrap(),
            serde_json::to_value(run).unwrap()
        );
        assert_eq!(store::get(&database, source.id).unwrap(), source);
        assert!(!queue.state().await.playing);
        assert!(attempts.try_recv().is_err());
        queues.release_maintenance(owner).await.unwrap();
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn maintenance_release_and_restored_play_never_retry_failed_tasks() {
        for outcome in [
            ExecutionResult::failure("failed"),
            ExecutionResult::retry("reconcile"),
        ] {
            let directory = tempdir().unwrap();
            let database = directory.path().join("maintenance-failed.sqlite3");
            store::test_initialize(&database).unwrap();
            let task = store::create(&database, input("Fail once")).unwrap();
            let (send, mut attempts) = mpsc::unbounded_channel();
            let queues = ProjectQueues::new(
                database.clone(),
                Arc::new(OutcomeExecutor(send)),
                UsageGuard::disabled(),
            );
            let queue = queues.for_project(task.project_id).unwrap();
            queue.set_playing(true).await.unwrap();
            let (id, complete) = tokio::time::timeout(Duration::from_secs(2), attempts.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(id, task.id);
            let owner = Uuid::new_v4();
            queues.acquire_maintenance(owner).await.unwrap();
            complete.send(outcome).unwrap();
            wait_queue(&queue, |state| state.active_task_ids.is_empty()).await;
            let failed = store::get(&database, task.id).unwrap();
            assert_eq!(failed.execution_state, ExecutionState::Failed);
            queue.set_playing(true).await.unwrap();
            queues.release_maintenance(owner).await.unwrap();
            assert_eq!(store::get(&database, task.id).unwrap(), failed);
            assert!(attempts.try_recv().is_err());
            // Only a fresh, deliberate Play outside maintenance may retry.
            queue.set_playing(true).await.unwrap();
            let (id, complete) = tokio::time::timeout(Duration::from_secs(2), attempts.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(id, task.id);
            complete.send(ExecutionResult::success("done")).unwrap();
            wait_queue(&queue, |state| state.active_task_ids.is_empty()).await;
            queues.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn maintenance_allows_active_task_routing_to_finish_without_successor_claim() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("maintenance-routing.sqlite3");
        store::test_initialize(&database).unwrap();
        let source = store::create(&database, input("Source")).unwrap();
        let target = store::create(&database, input("Target")).unwrap();
        judge_route(&database, source.id, target.id);
        let (send, mut attempts) = mpsc::unbounded_channel();
        let queues = ProjectQueues::new(
            database.clone(),
            Arc::new(OutcomeExecutor(send)),
            UsageGuard::disabled(),
        );
        let queue = queues.for_project(source.project_id).unwrap();
        queue.set_playing(true).await.unwrap();
        let (id, complete) = tokio::time::timeout(Duration::from_secs(2), attempts.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(id, source.id);
        let owner = Uuid::new_v4();
        queues.acquire_maintenance(owner).await.unwrap();
        complete
            .send(ExecutionResult::success("source finished"))
            .unwrap();

        let (decision_id, complete) = tokio::time::timeout(Duration::from_secs(2), attempts.recv())
            .await
            .unwrap()
            .unwrap();
        let decision = routing::decision(&database, decision_id).unwrap();
        assert_eq!(
            decision.source,
            routing::BoardRef::Task { task_id: source.id }
        );
        complete
            .send(ExecutionResult::success(r#"{"choice":"normal"}"#))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while queue
                .connection_decisions()
                .await
                .unwrap()
                .iter()
                .any(|decision| decision.status == "evaluating")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            routing::decision(&database, decision_id).unwrap().status,
            "resolved"
        );
        assert_eq!(
            store::get(&database, target.id).unwrap().execution_state,
            ExecutionState::Idle
        );
        assert!(queue.state().await.active_task_ids.is_empty());
        assert!(attempts.try_recv().is_err());
        queues.release_maintenance(owner).await.unwrap();
        let (id, complete) = tokio::time::timeout(Duration::from_secs(2), attempts.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(id, target.id);
        complete
            .send(ExecutionResult::success("target finished"))
            .unwrap();
        wait_queue(&queue, |state| state.active_task_ids.is_empty()).await;
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn named_model_edit_between_workflow_steps_preserves_frozen_definition() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("workflow-owner-model.sqlite3");
        store::test_initialize(&database).unwrap();
        let owner = store::create_managed_agent_in(
            &database,
            crate::types::DEFAULT_PROJECT_ID,
            serde_json::from_value(serde_json::json!({
                "name":"Owner", "model":"provider/old", "color":"#123abc"
            }))
            .unwrap(),
        )
        .unwrap();
        let (send, mut attempts) = mpsc::unbounded_channel();
        let queues = ProjectQueues::new(
            database.clone(),
            Arc::new(OutcomeExecutor(send)),
            UsageGuard::disabled(),
        );
        let queue = queues
            .for_project(crate::types::DEFAULT_PROJECT_ID)
            .unwrap();
        let definition = queue.create_workflow(serde_json::from_value(serde_json::json!({
            "name":"Owner policy across steps",
            "nodes":[
                {"id":"first","title":"First","operation":{"type":"task","task":{"title":"First","agent_id":owner.id}},"metadata":{}},
                {"id":"second","title":"Second","operation":{"type":"task","task":{"title":"Second","agent_id":owner.id}},"metadata":{}}
            ],
            "edges":[{"id":"next","sources":["first"],"target":"second","join":"all","condition":null,"loop_back":false}],
            "loops":[],"max_steps":10,"time_limit_seconds":60,"metadata":{}
        })).unwrap()).await.unwrap();
        let frozen = serde_json::to_value(&definition.definition).unwrap();
        let run = queue
            .start_workflow(
                definition.id,
                StartInput {
                    inputs: serde_json::json!({}),
                },
            )
            .await
            .unwrap();
        queue
            .control_workflow(
                run.id,
                Control {
                    action: Action::Resume,
                    node_id: None,
                    evidence: None,
                    revision: None,
                },
            )
            .await
            .unwrap();
        let (_, finish_first) = tokio::time::timeout(Duration::from_secs(2), attempts.recv())
            .await
            .unwrap()
            .unwrap();
        store::update_managed_agent_in(
            &database,
            crate::types::DEFAULT_PROJECT_ID,
            owner.id,
            UpdateManagedAgent {
                name: owner.name,
                color: owner.color,
                model: "provider/new".into(),
            },
        )
        .unwrap();
        finish_first.send(ExecutionResult::success("true")).unwrap();
        let (_, finish_second) = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(attempt) = attempts.try_recv() {
                    break attempt;
                }
                let state = queue.workflow_run(run.id).await.unwrap();
                assert!(
                    !state.terminal(),
                    "owner model edit rejected the next workflow step: {:?}",
                    state.error
                );
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        finish_second
            .send(ExecutionResult::success("true"))
            .unwrap();
        let completed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let state = queue.workflow_run(run.id).await.unwrap();
                if state.terminal() {
                    break state;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(completed.status, "succeeded");
        assert_eq!(serde_json::to_value(completed.definition).unwrap(), frozen);
        assert_eq!(
            serde_json::to_value(queue.workflow(definition.id).await.unwrap().definition).unwrap(),
            frozen
        );
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn maintenance_allows_owned_workflow_to_reach_natural_completion() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("maintenance-workflow.sqlite3");
        store::test_initialize(&database).unwrap();
        let (send, mut attempts) = mpsc::unbounded_channel();
        let queues = ProjectQueues::new(
            database,
            Arc::new(OutcomeExecutor(send)),
            UsageGuard::disabled(),
        );
        let queue = queues
            .for_project(crate::types::DEFAULT_PROJECT_ID)
            .unwrap();
        let definition = queue.create_workflow(serde_json::from_value(serde_json::json!({
            "name":"Drain owned workflow",
            "nodes":[
                {"id":"first","title":"First","operation":{"type":"task","task":input("First")},"metadata":{}},
                {"id":"second","title":"Second","operation":{"type":"task","task":input("Second")},"metadata":{}}
            ],
            "edges":[{"id":"edge","sources":["first"],"target":"second","join":"all","condition":null,"loop_back":false}],
            "loops":[],"max_steps":10,"time_limit_seconds":60,"metadata":{}
        })).unwrap()).await.unwrap();
        let run = queue
            .start_workflow(
                definition.id,
                StartInput {
                    inputs: serde_json::json!({}),
                },
            )
            .await
            .unwrap();
        queue
            .control_workflow(
                run.id,
                Control {
                    action: Action::Resume,
                    node_id: None,
                    evidence: None,
                    revision: None,
                },
            )
            .await
            .unwrap();
        let (first, complete) = tokio::time::timeout(Duration::from_secs(2), attempts.recv())
            .await
            .unwrap()
            .unwrap();
        let owner = Uuid::new_v4();
        queues.acquire_maintenance(owner).await.unwrap();
        complete.send(ExecutionResult::success("true")).unwrap();
        let (second, complete) = tokio::time::timeout(Duration::from_secs(2), attempts.recv())
            .await
            .unwrap()
            .unwrap();
        assert_ne!(first, second);
        complete.send(ExecutionResult::success("true")).unwrap();
        let completed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let run = queue.workflow_run(run.id).await.unwrap();
                if run.terminal() {
                    break run;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(completed.status, "succeeded");
        assert!(
            completed
                .attempts
                .iter()
                .all(|attempt| attempt.finished_at_ms.is_some())
        );
        assert_eq!(
            queues.maintenance_state().unwrap().operation_id,
            Some(owner)
        );
        queues.release_maintenance(owner).await.unwrap();
        assert!(!queue.state().await.playing);
        assert!(attempts.try_recv().is_err());
        queues.shutdown().await.unwrap();
    }
}
