use std::{
    collections::{HashMap, HashSet},
    future::Future,
    os::unix::fs::MetadataExt,
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::{
    sync::{Notify, mpsc, oneshot, watch},
    task::JoinHandle,
};
use uuid::Uuid;

mod supervisor;

use crate::{
    completion_checks::Registry,
    execution_support::{ExecutionError, now_ms},
    herdr::{Herdr, HerdrError},
    maintenance::{self, MaintenanceError, MaintenanceState},
    presence,
    questions::{self, Question, QuestionAnswer, QuestionSource, QuestionStatus},
    routing::{
        self, Configuration, Connection, Decision as ConnectionDecision, DecisionControl,
        Generation, SaveBody,
    },
    store,
    store::workspace_goals,
    types::{
        AfkTaskDeletion, AgenticLoopPattern, AskUserMessage, AskUserPrompt, AssignContextSpace,
        CleanupCompletedResponse, ControlManagedAgent, CreateManagedAgent, CreateTask, CreateTaskList, ExecutionState,
        GoalReport, HumanOutcome, LoopProgress, ManagedAgent, ManagedAgentList, Project, ProjectParallelism,
        QueueState, ReorderTasks, Status, Task, TaskConfig, TaskExecutionActivity, TaskKind,
        TaskList, TaskStatusResult, UpdateManagedAgent, UpdateTask, UserMode, UserPresence,
        CompletionCheckState, ProjectGoals, SubmitCompletionCandidate, UpdateProjectGoals,
    },
    usage::UsageGuard,
};

pub type ExecutionFuture = Pin<Box<dyn Future<Output = ExecutionResult> + Send>>;
pub type CloseFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;
pub type ModelChangeFuture = Pin<Box<dyn Future<Output = Result<(), QueueError>> + Send>>;
/// Some(revision) is an authenticated observation of an absent, unenrolled root.
pub type RosterFuture = Pin<Box<dyn Future<Output = Result<Option<u64>, String>> + Send>>;
pub type WorkerObservationFuture = Pin<Box<dyn Future<Output = WorkerObservation> + Send>>;
pub type WatchFuture = Pin<Box<dyn Future<Output = Result<Option<crate::watchdog::WatchSample>, String>> + Send>>;
pub type WatchStopFuture = Pin<Box<dyn Future<Output = Result<bool, String>> + Send>>;

#[derive(Debug)]
pub enum WorkspaceGoalOutcome {
    Valid,
    Invalid(String),
    Inferred(String),
    NoEvidence,
}
pub type WorkspaceGoalFuture = Pin<Box<dyn Future<Output = Result<WorkspaceGoalOutcome, String>> + Send>>;

type NativeCreation = (crate::native_launch::Launch, Arc<crate::executor::VerifiedOmpExecutor>);

#[derive(Clone)]
pub enum WorkerObservation {
    Running,
    Finished(ExecutionResult),
    Gone { before_dispatch: bool },
    Cleanup { runtime: Uuid, phase: &'static str, reason: String },
    Unknown(String),
    Waiting,
}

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
    fn ready(&self, project: Uuid) -> CloseFuture;
    fn verify_project(&self, project: Uuid) -> CloseFuture {
        self.ready(project)
    }
    fn provision(&self, _task: Task) -> CloseFuture {
        Box::pin(async { Ok(()) })
    }
    fn release(&self, _task: Task) -> CloseFuture {
        Box::pin(async { Ok(()) })
    }
    /// Observe only previously enrolled physical runtimes. Implementations with
    /// no native runtime ledger have no external exits to synchronize.
    fn observe_native_exits(&self, _project: Uuid, _wake: Arc<Notify>) -> CloseFuture {
        Box::pin(async { Ok(()) })
    }
    /// Called only when the queue no longer has a local execution future.
    /// Missing observations are never permission to reclaim a slot.
    fn observe_expected_worker(
        &self, _task: Task, _attempt: Uuid, _dispatch: Option<String>,
    ) -> WorkerObservationFuture {
        Box::pin(async { WorkerObservation::Unknown("No exact worker observation is available.".into()) })
    }
    /// Only native executors can provision a scoped recovery seat. This future
    /// belongs to the existing project actor, not to a new task or scheduler.
    fn recovery_turn(&self, _task: &Task, _attempt: Uuid, _wake: Arc<Notify>, _cancel: Cancellation) -> Result<Option<CloseFuture>, String> {
        Ok(None)
    }
    /// Read-only probe. Unsupported adapters supply no affirmative evidence.
    fn watch_sample(&self, _task: Task, _attempt: Uuid, _dispatch: String) -> WatchFuture {
        Box::pin(async { Ok(None) })
    }
    /// The durable reservation precedes this single guarded native operation.
    fn watch_stop(&self, _task: Task, _attempt: Uuid, _dispatch: String, _sample: crate::watchdog::WatchSample) -> WatchStopFuture {
        Box::pin(async { Err("Guarded native turn retirement is unavailable.".into()) })
    }
    fn expected_completion_path(&self, _dispatch: Option<&str>) -> Option<PathBuf> {
        None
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
    fn review_workspace_goals(
        &self, _project: Uuid, _goals: ProjectGoals, _model: Option<String>, _cancellation: Cancellation,
    ) -> WorkspaceGoalFuture {
        Box::pin(async { Err("Workspace goals reviewer is unavailable.".into()) })
    }
    fn supervise_workspace(
        &self, _project: Uuid, _goals: ProjectGoals, _reason: crate::supervision::Reason, _cancellation: Cancellation,
    ) -> crate::supervision::ReviewFuture {
        Box::pin(async { Err("Workspace progress assessor is unavailable.".into()) })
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
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub enum FailureKind {
    Task,
    Operational,
    WatchdogStopped,
    Budget,
    HumanDeferred,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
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
    /// Authenticated goal evidence, independent of native process completion.
    pub goal_report: Option<GoalReport>,
    /// Native preparation returned before issuing any task command. Settlement
    /// rechecks the original unpublished dispatch ledger; this alone is never authority.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub undispatched_goal: bool,
}
impl ExecutionResult {
    #[cfg(test)]
    pub(crate) fn verified_fixture(output: impl Into<String>) -> Self {
        Self {
            goal_report: Some(GoalReport {
                outcome: crate::types::GoalOutcome::Succeeded,
                reason: "Controlled test executor reached its completion boundary.".into(),
                evidence: "The test fixture released and acknowledged this turn.".into(),
                replay_safe: false,
            }),
            ..Self::success(output)
        }
    }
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
            goal_report: None,
            undispatched_goal: false,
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
            goal_report: None,
            undispatched_goal: false,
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
    Execution(#[from] ExecutionError),
    #[error(transparent)]
    Maintenance(#[from] MaintenanceError),
    #[error("{0}")]
    Unavailable(String),
}

type Reply<T> = oneshot::Sender<Result<T, QueueError>>;
enum Request {
    Playing(bool, Reply<QueueState>),
    SetGoals(UpdateProjectGoals, Reply<ProjectGoals>),
    SubmitCompletionCandidate(SubmitCompletionCandidate, Reply<CompletionCheckState>),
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
    CreateManagedAgent(CreateManagedAgent, Herdr, Option<Box<NativeCreation>>, Reply<ManagedAgent>),
    UpdateManagedAgent(Uuid, UpdateManagedAgent, Reply<ManagedAgent>),
    ControlManagedAgent(Uuid, ControlManagedAgent, Reply<ManagedAgent>),
    DeleteManagedAgent(Uuid, Reply<()>),
    DeleteOwnedRuntime(String, Uuid, Reply<()>),
    Shutdown(Reply<()>),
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
            Self::SetGoals(_, r) => { reply!(r); }
            Self::SubmitCompletionCandidate(_, r) => { reply!(r); }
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
            | Self::CreateManagedAgent(_, _, _, r)
            | Self::UpdateManagedAgent(_, _, r)
            | Self::ControlManagedAgent(_, _, r) => {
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
    wake: Arc<Notify>,
}

#[derive(Clone)]
pub struct ProjectQueues {
    database: PathBuf,
    executor: Executor,
    checks: Registry,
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
    /// Terminal evidence observed while draining; never itself confirms cleanup.
    interrupted: Option<ExecutionResult>,
}
struct ActiveRouting {
    id: Uuid,
    /// None for a code-generation request; otherwise the exact evaluation event.
    evaluation_event: Option<i64>,
    cancellation: watch::Sender<bool>,
    handle: Option<JoinHandle<ExecutionResult>>,
    cancelled: bool,
    cleanup_incomplete: bool,
}
struct GoalReview {
    stamp: workspace_goals::Stamp,
    explicit_model: bool,
    cancellation: watch::Sender<bool>,
    handle: JoinHandle<Result<WorkspaceGoalOutcome, String>>,
}
struct PendingList {
    input: CreateTaskList,
    binding_revision: u64,
    reply: Reply<TaskList>,
}
struct ActiveList {
    model: String,
    goals_revision: u64,
    binding_revision: u64,
    cancellation: watch::Sender<bool>,
    handle: Option<JoinHandle<ExecutionResult>>,
    reply: Option<Reply<TaskList>>,
}
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum CompletionOwner {
    Task(Uuid),
    Routing(Uuid),
}

struct PendingCompletion {
    result: ExecutionResult,
    received_at_ms: u64,
    retry_at: Option<tokio::time::Instant>,
    persistence_error: Option<String>,
    settlement: store::WorkerSettlement,
}

struct Worker {
    database: PathBuf,
    project_id: Uuid,
    close_executor: bool,
    stopping: Arc<AtomicBool>,
    executor: Executor,
    checks: Registry,
    wake: Arc<Notify>,
    state: QueueState,
    active: HashMap<Uuid, Active>,
    pending_completions: HashMap<CompletionOwner, PendingCompletion>,
    reconciled_completion_error: Option<String>,
    published: watch::Sender<QueueState>,
    shutdown_ack: Arc<AtomicBool>,
    playback: Option<crate::idle_inhibit::Lease>,
    routing_active: Option<ActiveRouting>,
    list_active: Option<ActiveList>,
    pending_list: Option<PendingList>,
    goal_review: Option<GoalReview>,
    supervisor: Option<supervisor::Review>,
    review_requested: bool,
    review_failure: Option<(workspace_goals::Stamp, String)>,
    resume_dispatch_after_review: bool,
    recovery_turn: Option<(watch::Sender<bool>, JoinHandle<Result<(), String>>)>,
    usage: UsageGuard,
    retry_tasks: HashSet<Uuid>,
    reconciling: bool,
    ownership_error: Option<String>,
    roster_error: Option<String>,
    receipt_watches: Vec<(PathBuf, Option<(u64, u64, i64, i64)>)>,
}

fn receipt_stamp(path: &std::path::Path) -> Option<(u64, u64, i64, i64)> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    Some((metadata.ino(), metadata.len(), metadata.mtime(), metadata.mtime_nsec()))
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
            Registry::default(),
        )
    }

    pub fn new_in(
        database: PathBuf,
        executor: Executor,
        project_id: Uuid,
        usage: UsageGuard,
    ) -> Self {
        Self::new_with_close(database, executor, project_id, true, usage, None, true, Arc::default(), Registry::default())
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
        checks: Registry,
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
            idle_wait: None,
            ask_user_prompt: None,
            ask_user_messages: Vec::new(),
            ask_user_status: None,
            usage: usage.snapshot(),
        };
        let (published, state) = watch::channel(initial.clone());
        let (requests, receiver) = mpsc::channel(64);
        let shutdown_ack = Arc::<AtomicBool>::default();
        let wake = Arc::new(Notify::new());
        tokio::spawn(
            Worker {
                database,
                project_id,
                close_executor,
                stopping,
                executor: executor.clone(),
                checks,
                wake: wake.clone(),
                state: initial,
                active: HashMap::new(),
                pending_completions: HashMap::new(),
                reconciled_completion_error: None,
                routing_active: None,
                list_active: None,
                pending_list: None,
                goal_review: None,
                supervisor: None,
                review_requested: false,
                review_failure: None,
                resume_dispatch_after_review: false,
                recovery_turn: None,
                published,
                shutdown_ack: shutdown_ack.clone(),
                playback,
                usage,
                retry_tasks: HashSet::new(),
                reconciling: false,
                ownership_error: None,
                roster_error: None,
                receipt_watches: Vec::new(),
            }
            .run(receiver, recover),
        );
        Self {
            requests,
            state,
            executor,
            shutdown_ack,
            wake,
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
            if task.status == Status::Doing && task.execution_state == ExecutionState::Running
                && task.task_kind == TaskKind::AgenticLoop
                && let Some(progress) = self.loop_progress_snapshot(task.id) {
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
    pub(crate) async fn set_goals(&self, input: UpdateProjectGoals) -> Result<ProjectGoals, QueueError> {
        self.request(|reply| Request::SetGoals(input, reply)).await
    }
    pub(crate) async fn submit_completion_candidate(&self, input: SubmitCompletionCandidate) -> Result<CompletionCheckState, QueueError> {
        self.request(|reply| Request::SubmitCompletionCandidate(input, reply)).await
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
        self.request(|reply| Request::CreateManagedAgent(input, herdr, None, reply))
            .await
    }
    pub(crate) async fn create_native_agent(
        &self, input: CreateManagedAgent, source: Herdr, launch: crate::native_launch::Launch,
        executor: Arc<crate::executor::VerifiedOmpExecutor>,
    ) -> Result<ManagedAgent, QueueError> {
        self.request(|reply| Request::CreateManagedAgent(input, source, Some(Box::new((launch, executor))), reply)).await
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
        Self::new_with_checks(database, executor, usage, Registry::default())
    }

    pub fn completion_checks(&self) -> &Registry { &self.checks }

    pub fn new_with_checks(database: PathBuf, executor: Executor, usage: UsageGuard, checks: Registry) -> Self {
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
                        checks.clone(),
                    )),
                );
            }
        }
        Self {
            database,
            executor,
            checks,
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
                    self.checks.clone(),
                ))
            })
            .clone()
            .ok_or_else(stopped)
    }

    pub async fn remove_project(&self, project_id: Uuid) -> Result<(), QueueError> {
        store::require_project(&self.database, project_id)?;
        let queue = {
            let mut queues = self.queues.lock().expect("project queue lock");
            if self.stopping.load(Ordering::Acquire) { return Err(stopped()); }
            queues.entry(project_id).or_insert(None).clone()
        };
        if let Some(queue) = queue {
            let queues = self.queues.clone();
            let stopping = self.stopping.clone();
            // Keep the ownership boundary registered until cleanup succeeds. A
            // disconnected caller must not abandon cleanup or its final removal.
            tokio::spawn(async move {
                queue.shutdown().await?;
                let mut queues = queues.lock().expect("project queue lock");
                // A backend-wide drain can retain live native seats. Its actor
                // acknowledgement is never authority to delete project data.
                // begin_shutdown uses this same lock to fence the disposition.
                if stopping.load(Ordering::Acquire) { return Err(stopped()); }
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
                    self.checks.clone(),
                ));
            }
            Some(Some(queue)) if queue.requests.is_closed() => {
                return Err(queue.unavailable());
            }
            Some(Some(queue)) => queue.wake.notify_one(),
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn wake_workspace_reconciliation(&self, project: Uuid) {
        if let Some(Some(queue)) = self.queues.lock().expect("project queue lock").get(&project) {
            queue.wake.notify_one();
        }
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
        store::supervision::planner_closed(&self.database,None)?;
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

    fn remember_active(
        &mut self, task: Task, kind: ActiveKind, cancellation: watch::Sender<bool>,
        handle: Option<JoinHandle<ExecutionResult>>,
    ) {
        self.cancel_completion_check();
        let id = task.id;
        self.state.active_task_ids.push(id);
        self.active.insert(id, Active { id, task, kind, cancellation, handle, interrupted: None });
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

    fn reject_pending_list(&mut self, error: QueueError) {
        if let Some(list) = self.pending_list.take() { let _ = list.reply.send(Err(error)); }
    }

    fn cancel_goal_review(&mut self) {
        self.cancel_supervisor();
        if let Some(review) = &self.goal_review { review.cancellation.send_replace(true); }
    }

    fn set_goals(&mut self, input: UpdateProjectGoals) -> Result<ProjectGoals, QueueError> {
        let saved = store::set_project_goals(&self.database, self.project_id, input)?;
        self.cancel_goal_review();
        self.reject_pending_list(store::StoreError::ProjectConflict("Workspace goals changed before orchestration.".into()).into());
        if let Some(list) = &self.list_active { list.cancellation.send_replace(true); }
        self.review_requested = true;
        self.review_failure = None;
        // Saving text is not Play. In particular resolving an invalid revision
        // never silently restores either the old intent or active dispatch.
        self.wake.notify_one();
        self.publish();
        Ok(saved)
    }

    /// Drive the model off the actor, keeping at most one owned call (including
    /// cancellation/cleanup). Optional blank inference does not block ordinary
    /// work; authored text must pass review before further execution admissions.
    fn progress_goals(&mut self) -> Result<bool, QueueError> {
        let permitted = self.poll_goal_gate()?;
        if permitted && self.resume_dispatch_after_review && self.state.playing {
            self.resume_dispatch_after_review = false;
            self.executor.set_dispatch_paused(self.project_id, false);
        }
        Ok(permitted)
    }

    fn poll_goal_gate(&mut self) -> Result<bool, QueueError> {
        if self.pending_list.is_some() && let Err(error) = self.require_admission().and_then(|()| self.require_usage_available()) {
            self.reject_pending_list(error);
        }
        if !self.review_requested { return Ok(true); }
        let current = workspace_goals::snapshot(&self.database, self.project_id)?;
        if let Some(reason) = &current.reason {
            self.reject_pending_list(workspace_goals::decision_conflict(reason).into());
            return Ok(false);
        }
        if self.goal_review.as_ref().is_some_and(|r| r.stamp != current.stamp) {
            self.cancel_goal_review();
        }
        if current.needs_review() {
            let blank = current.goals.goals.trim().is_empty();
            if let Some((stamp, error)) = &self.review_failure && *stamp == current.stamp {
                if self.pending_list.is_some() { self.reject_pending_list(QueueError::Unavailable(error.clone())); }
            } else if self.goal_review.is_none() && !self.stopping.load(Ordering::Acquire)
                && self.pending_completions.is_empty() && !self.maintenance_held()? && !self.usage.snapshot().paused
                && !self.usage.resources.throttled()
            {
                let model = self.pending_list.as_ref().map(|list| list.input.model.clone());
                let explicit_model = model.is_some();
                self.review_failure = None;
                let (cancellation, receiver) = watch::channel(false);
                let handle = tokio::spawn(self.executor.review_workspace_goals(
                    self.project_id, current.goals, model, Cancellation(receiver)));
                self.goal_review = Some(GoalReview { stamp: current.stamp, cancellation, handle, explicit_model });
            }
            return Ok(blank && self.pending_list.is_none());
        }
        if self.pending_list.is_some() {
            if let Err(error) = self.start_reviewed_list(current.goals) { self.reject_pending_list(error); }
        }
        // The authoritative revision was accepted. Only a later edit (or
        // a new explicit encounter) needs another lookup on the actor.
        if current.reviewed { self.review_requested = false; }
        Ok(self.pending_list.is_none())
    }

    fn start_reviewed_list(&mut self, goals: ProjectGoals) -> Result<(), QueueError> {
        self.require_admission()?;
        self.require_usage_available()?;
        let list = self.pending_list.as_ref().expect("pending list");
        if goals.revision != list.input.expected_goals_revision {
            return Err(store::StoreError::ProjectConflict("Workspace goals changed before orchestration.".into()).into());
        }
        if goals.goals.trim().is_empty() {
            return Err(store::StoreError::ProjectConflict("Auto-fill couldn't infer goals from this workspace. Enter goals or add tasks before using Orchestrate.".into()).into());
        }
        let project = crate::project_binding::require_ready(&self.database, self.project_id)?;
        if project.workspace_binding.revision != list.binding_revision
            || project.workspace_binding.workspace_id.as_ref() != Some(&list.input.space_id)
            || !self.active.is_empty() || self.routing_active.is_some() || self.list_active.is_some()
            || routing::pending_plain_in(&self.database, self.project_id)?.is_some()
        {
            return Err(ExecutionError::Conflict("Workspace ownership changed before orchestration.".into()).into());
        }
        let PendingList { mut input, reply, binding_revision } = self.pending_list.take().expect("pending list");
        input.goals = goals.goals;
        let model = input.model.clone();
        let (cancellation, receiver) = watch::channel(false);
        self.executor.set_dispatch_paused(self.project_id, false);
        self.cancel_completion_check();
        let handle = tokio::spawn(self.executor.generate_list(input, self.project_id, Cancellation(receiver)));
        self.list_active = Some(ActiveList { model, goals_revision: goals.revision, binding_revision, cancellation, handle: Some(handle), reply: Some(reply) });
        Ok(())
    }

    fn complete_goal_review(&mut self, result: Result<WorkspaceGoalOutcome, String>) -> Result<(), QueueError> {
        let review = self.goal_review.take().expect("polled goals review");
        if !*review.cancellation.borrow() && !self.stopping.load(Ordering::Acquire) {
            let outcome = result.and_then(|outcome| workspace_goals::finish(&self.database, self.project_id, review.stamp, &outcome)
                .map(|applied| applied.then_some(outcome)).map_err(|error| error.to_string()));
            match outcome {
                Ok(Some(WorkspaceGoalOutcome::Invalid(reason))) => {
                    self.state.playing = false;
                    self.retry_tasks.clear();
                    self.resume_dispatch_after_review = false;
                    self.executor.set_dispatch_paused(self.project_id, true);
                    if let Some((cancel, _)) = &self.recovery_turn { cancel.send_replace(true); }
                    self.reject_pending_list(workspace_goals::decision_conflict(&reason).into());
                    self.interrupt_active_watches()?;
                }
                Ok(Some(WorkspaceGoalOutcome::Inferred(_))) => {
                    if let Some(list) = &mut self.pending_list && list.input.expected_goals_revision == review.stamp.revision {
                        list.input.expected_goals_revision += 1;
                    }
                }
                Ok(Some(WorkspaceGoalOutcome::Valid)) if self.state.playing => self.wake.notify_one(),
                // An automatic assessment may already have owned this revision
                // when Orchestrate supplied an explicit, available model.
                Err(message) if review.explicit_model || self.pending_list.is_none() => {
                    self.review_failure = Some((review.stamp, format!("Workspace goals review unavailable: {message}")));
                }
                _ => {}
            }
        }
        self.progress_goals()?;
        self.publish();
        Ok(())
    }

    fn require_execution_goals(&mut self) -> Result<(), QueueError> {
        self.review_requested = true;
        if self.pending_list.is_some() || !self.progress_goals()? {
            let review = workspace_goals::review(&self.database, self.project_id)?;
            return Err(review.reason.as_deref().map(workspace_goals::decision_conflict)
                .unwrap_or_else(|| store::StoreError::ProjectConflict("Workspace goals are being reviewed; wait before starting execution.".into())).into());
        }
        Ok(())
    }

    fn require_admission(&self) -> Result<(), QueueError> {
        if self.stopping.load(Ordering::Acquire) {
            return Err(stopped());
        }
        if !self.pending_completions.is_empty() {
            return Err(Self::completion_pending());
        }
        if store::supervision::planner_owned(&self.database,self.project_id)? {
            return Err(QueueError::Unavailable("Wait for the workspace planner to finish before starting new work.".into()));
        }
        if let Some(owner) = maintenance::get(&self.database)?.operation_id {
            return Err(MaintenanceError::Conflict(format!(
                "New work is on hold until maintenance operation {owner} finishes."
            ))
            .into());
        }
        Ok(())
    }

    async fn maintenance_changed(&mut self) -> Result<(), QueueError> {
        let held = self.maintenance_held()?;
        if held {
            self.cancel_supervisor();
            store::supervision::suspend_idle(&self.database,self.project_id)?;
        }
        // Neither a maintenance release nor restored Play intent retries failures.
        self.retry_tasks.clear();
        let result = if held { self.interrupt_active_watches() } else {
            self.reconcile_expected_workers().await?;
            self.launch()
        };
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
                            "Task cleanup is incomplete. Verify who owns the running task before deferring it.".into(),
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
                "Task cleanup is incomplete. Verify who owns the running task before deleting it.".into(),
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

    fn require_usage_available(&self) -> Result<(), QueueError> {
        if self.usage.resources.throttled() {
            return Err(ExecutionError::Conflict(
                "The host is low on resources. Playback will resume automatically when resources are available. Manual starts are blocked until then.".into(),
            ).into());
        }
        if self.usage.snapshot().paused {
            return Err(ExecutionError::Conflict(
                "New work is on hold until provider quota is available. Playback will resume automatically. Manual starts are blocked until then.".into(),
            ).into());
        }
        Ok(())
    }

    fn start_generation(&mut self, config: Configuration) -> Result<Generation, QueueError> {
        self.require_admission()?;
        self.require_execution_goals()?;
        crate::project_binding::require_ready(&self.database, self.project_id)?;
        self.require_usage_available()?;
        if self.state.playing
            || !self.active.is_empty()
            || self.routing_active.is_some()
            || self.list_active.is_some()
            || routing::pending_plain_in(&self.database, self.project_id)?.is_some()
        {
            return Err(ExecutionError::Conflict("Pause playback and finish any active tasks, task lists or Connection decisions before generating code.".into()).into());
        }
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
            evaluation_event: None,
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
            .filter(|a| a.evaluation_event.is_none() && a.id == id)
            .ok_or_else(|| {
                ExecutionError::Conflict(
                    "This backend doesn't control the generation process. Check its status after restart.".into(),
                )
            })?;
        active.cancelled = true;
        active.cancellation.send_replace(true);
        generation.status = "cancelled".into();
        generation.error = Some(
            "Cancellation requested. Trackr will keep control of the process until cleanup finishes.".into(),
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
            return Ok(());
        }
        if (self.usage.snapshot().paused || self.usage.resources.throttled()) && d.status == "evaluating" {
            return Ok(());
        }
        if self.routing_active.is_some() {
            return Ok(());
        }
        // pending_plain selects a nonterminal index. A terminal snapshot here
        // is a structural conflict, not an instruction to evaluate or Pause.
        if d.status == "resolved" {
            self.ownership_error = Some(format!("Decision {} has conflicting terminal and lookup state. Admission held for revision-checked recovery.", d.id));
            if let Some((source, attempt)) = routing::recovery::observe(&self.database,self.project_id,d.id)? {
                self.offer_recovery(&source,attempt)?;
            }
            self.publish();
            return Ok(());
        }
        if d.status != "evaluating" {
            if d.status != "waiting" || d.error.is_some() {
                self.state.playing = false;
            } else {
                self.observe_checked_decision_wait()?;
            }
            self.state.error = d.error;
            self.publish();
            return Ok(());
        }
        let c = routing::revision_in(&self.database, self.project_id, d.connection_id, d.revision)?;
        let (cancellation, receiver) = watch::channel(false);
        let id = d.id;
        let (event, returned) = routing::evaluation_owner(&self.database, self.project_id, id)?;
        self.cancel_completion_check();
        let handle = if let Some(result) = returned {
            // The actor will apply the retained return through its normal
            // completion path. Never invoke the evaluator to recover a write.
            tokio::spawn(async move { result })
        } else {
            tokio::spawn(routing::evaluate_in(
                self.executor.clone(), self.project_id,
                crate::project_binding::require_ready(&self.database, self.project_id)?
                    .workspace_binding.cwd.expect("ready project cwd"),
                c, d, Cancellation(receiver),
            ))
        };
        self.routing_active = Some(ActiveRouting {
            id,
            evaluation_event: Some(event),
            cancellation,
            handle: Some(handle),
            cancelled: false,
            cleanup_incomplete: false,
        });
        Ok(())
    }
    fn finish_routing(&mut self, result: ExecutionResult) -> Result<(), QueueError> {
        self.finish_routing_result(&result)
    }

    fn finish_routing_result(
        &mut self,
        result: &ExecutionResult,
    ) -> Result<(), QueueError> {
        let Some(active) = self.routing_active.as_mut() else {
            return Ok(());
        };
        active.handle = None;
        let (id, event, cancelled) = (active.id, active.evaluation_event, active.cancelled);
        if !result.cleanup_complete {
            active.cleanup_incomplete = true;
            let error = result.error.clone().unwrap_or_else(|| {
                "Connection process cleanup incomplete; ownership retained".into()
            });
            if event.is_none() {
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
        let Some(event) = event else {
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
        };
        if !cancelled {
            routing::retain_evaluation(&self.database, self.project_id, id, event, result)?;
        }
        let decision = routing::complete_evaluation_in(
            &self.database,
            self.project_id,
            id,
            result,
            cancelled,
        )?;
        self.executor.clear_task(id, None);
        self.routing_active = None;
        let resolved = decision.status == "resolved";
        if !resolved {
            if decision.status != "waiting" || decision.error.is_some() {
                self.state.playing = false;
            }
            self.state.error = decision.error;
        }
        if self.state.playing
            && (resolved || presence::get(&self.database)?.mode == UserMode::Afk)
        {
            self.launch()?;
        }
        self.publish();
        Ok(())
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
                self.require_execution_goals()?;
                self.require_usage_available()?;
                if self.routing_active.is_some()
                    || !self.active.is_empty()
                    || self.list_active.is_some()
                {
                    return Err(ExecutionError::Conflict(
                        "Wait for the current operation or cleanup to finish before using the queue.".into(),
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
                    return Err(ExecutionError::Validation(
                        "evidence is only valid for retry".into(),
                    )
                    .into());
                }
                if let Some(active) = self
                    .routing_active
                    .as_mut()
                    .filter(|a| a.evaluation_event.is_some() && a.id == id)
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
                    "Decision cancelled. No option was selected and no Connection was followed. The queue will stay paused until you select Play.",
                )?;
                questions::refresh(&self.database)?;
                Ok(d)
            }
            _ => Err(
                ExecutionError::Validation("decision action must be retry or cancel".into()).into(),
            ),
        }
    }
    fn sync_playback_inhibition(&mut self) {
        let Some(playback) = &mut self.playback else {
            return;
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
        playback.set_playing(self.state.playing || orchestration_playing);
    }

    fn state_snapshot(&self) -> QueueState {
        let mut state = self.state.clone();
        if !state.playing || !self.active.is_empty() || self.routing_active.is_some() || self.list_active.is_some()
            || state.maintenance.operation_id.is_some() || self.usage.snapshot().paused {
            state.idle_wait = None;
        }
        let pending = self.pending_completions.iter().min_by_key(|(owner, receipt)| {
            (receipt.retry_at.is_some(), receipt.received_at_ms, **owner)
        });
        if let Some((_, receipt)) = pending {
            state.error = receipt.persistence_error.as_ref().map(|error| {
                format!("Execution completion not durable; admissions held ({} pending): {error}",
                    self.pending_completions.len())
            });
        } else if state.error.is_none() && !state.playing {
            state.error = self.reconciled_completion_error.as_ref().map(|error| {
                format!("Execution completion committed after a persistence error; playback remains paused: {error}")
            });
        }
        // Ownership diagnostics do not toggle the user's playback intent.
        if state.error.is_none() {
            state.error = self.ownership_error.as_ref().or(self.roster_error.as_ref()).cloned();
        }
        if state.error.is_none() && let Some((stamp, error)) = &self.review_failure && stamp.revision > 0 {
            state.error = Some(error.clone());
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
        let observed = self.executor.observe_native_exits(self.project_id, self.wake.clone()).await;
        let mut errors: Vec<_> = observed.err().into_iter().collect();
        // Native /model observations commit the same selected owner policy as
        // Trackr edits. Keep actor snapshots current without touching dispatch
        // or attempt provenance captured for an already-running call.
        for agent in store::list_managed_agents_in(&self.database, self.project_id)?.agents {
            for active in self.active.values_mut().filter(|active| active.task.agent_id == Some(agent.id)) {
                active.task.model = Some(agent.model.clone());
                active.task.assigned_agent = Some(agent.clone());
            }
        }
        let pending = store::pending_native_exits(&self.database, self.project_id)?;
        let mut orphaned = HashSet::new();
        if !pending.is_empty() {
            for worker in store::expected_workers(&self.database, self.project_id)? {
                if self.active.get(&worker.task.id).and_then(|active| active.handle.as_ref())
                    .is_none_or(JoinHandle::is_finished)
                {
                    orphaned.insert(worker.task.agent_slot());
                    if let Some(owner) = worker.task.agent_id {
                        orphaned.insert(format!("agent:{owner}"));
                    }
                }
            }
        }
        // The receipt survives a turn failure, cleanup, or backend restart.
        // The actor (not the observer) owns cancellation, history and admission.
        for (slot, runtime) in pending {
            if orphaned.contains(&slot) {
                continue; // Recover the attempt before processing deletion.
            }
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

    async fn reconcile_expected_workers(&mut self) -> Result<(), QueueError> {
        self.reconciling = true;
        self.receipt_watches.clear();
        // Recommit completed results through the original owner; never invoke
        // the worker/evaluator again. Unconfirmed cleanup is not a result.
        let mut pending: Vec<_> = self.pending_completions.iter()
            .filter(|(_, receipt)| receipt.result.cleanup_complete && receipt.retry_at.is_none())
            .map(|(&owner, _)| owner).collect();
        pending.sort_unstable();
        for owner in pending {
            let receipt = self.pending_completions.remove(&owner).expect("retained completion");
            self.persist_completion(owner, receipt).await;
        }
        let result = self.reconcile_expected_workers_inner().await;
        self.reconciling = false;
        result
    }

    fn interrupt_active_watches(&self) -> Result<(), QueueError> {
        for worker in store::expected_workers(&self.database, self.project_id)? {
            store::interrupt_watch(&self.database, &worker.task, worker.attempt)?;
        }
        Ok(())
    }

    /// Runs only from the existing reconciliation actor. A sample is evidence,
    /// never an admission, a replacement execution future or a completion.
    async fn check_live_attempt(
        &self, task: &Task, attempt: Uuid, dispatch: Option<&str>,
    ) -> Result<Option<String>, QueueError> {
        let Some(dispatch) = dispatch.filter(|d| *d != "null" && task.supports_goal_report()) else {
            return Ok(None);
        };
        if !self.state.playing || self.executor.dispatch_paused(self.project_id)
            || self.usage.snapshot().paused || maintenance::get(&self.database)?.operation_id.is_some()
            || self.usage.resources.held(task.id)
            || task.assigned_agent.as_ref().is_some_and(|agent| agent.paused)
        {
            store::interrupt_watch(&self.database, task, attempt)?;
            return Ok(None);
        }
        let sample = match self.executor.watch_sample(task.clone(), attempt, dispatch.into()).await {
            Ok(Some(sample)) => sample,
            Ok(None) => {
                store::interrupt_watch(&self.database, task, attempt)?;
                return Ok(None);
            }
            Err(detail) => {
                store::interrupt_watch(&self.database, task, attempt)?;
                return Ok(store::record_worker_incident(&self.database, task, attempt,
                    store::WorkerIssue::ObservationUnknown, &detail, None, now_ms())?);
            }
        };
        if matches!(store::sample_watchdog(&self.database, task, attempt, &sample, now_ms())?,
                crate::watchdog::WatchDecision::Stop) {
            let response = self.executor.watch_stop(task.clone(), attempt, dispatch.into(), sample.clone()).await;
            store::watch_stop_readback(&self.database, task, attempt, &sample,
                matches!(response, Ok(true)), now_ms())?;
            if let Err(detail) = response {
                return Ok(store::record_worker_incident(&self.database, task, attempt,
                    store::WorkerIssue::ObservationUnknown, &detail, None, now_ms())?);
            }
        }
        Ok(None)
    }

    async fn reconcile_expected_workers_inner(&mut self) -> Result<(), QueueError> {
        use store::WorkerSettlement::{Cancelled, GoneWithUnknownEffects, LostBeforeDispatch, Recovered};
        let mut diagnostic = None;
        for store::ExpectedWorker { mut task, attempt, dispatch, result, cancelled, cleanup_verified } in
            store::expected_workers(&self.database, self.project_id)?
        {
            if self.stopping.load(Ordering::Acquire) {
                break;
            }
            let id = task.id;
            if self.pending_completions.contains_key(&CompletionOwner::Task(id)) {
                continue;
            }
            if let Some(active) = self.active.get(&id) {
                // A future (including a ready but not yet joined future) is
                // the owner. A slow run, quota wait or human wait isn't loss.
                if active.task.execution_attempt != Some(attempt) || active.kind == ActiveKind::PromptUserToCompleteTask {
                    continue;
                }
                if let Some(handle) = &active.handle {
                    if !cancelled && !handle.is_finished() && result.is_none() && !cleanup_verified
                        && let Some(message) = self.check_live_attempt(&task, attempt, dispatch.as_deref()).await?
                    {
                        diagnostic.get_or_insert(message);
                        self.offer_recovery(&task, attempt)?;
                    }
                    continue;
                }
            }
            if task.task_kind == TaskKind::PromptUserToCompleteTask && !cancelled {
                task.execution_attempt = Some(attempt);
                let (cancellation, _) = watch::channel(false);
                self.remember_active(task, ActiveKind::PromptUserToCompleteTask, cancellation, None);
                continue;
            }
            let mut terminal_published = false;
            if task.supports_goal_report()
                && let Some(path) = self.executor.expected_completion_path(dispatch.as_deref())
            {
                let stamp = receipt_stamp(&path);
                terminal_published = stamp.is_some();
                self.receipt_watches.push((path, stamp));
            }
            let observation = match result {
                Some(stopped) if stopped.failure_kind == FailureKind::WatchdogStopped && terminal_published =>
                    self.executor.observe_expected_worker(task.clone(), attempt, dispatch.clone()).await,
                Some(result) if result.cleanup_complete => WorkerObservation::Finished(result),
                _ if cleanup_verified => WorkerObservation::Gone { before_dispatch: false },
                _ => self.executor.observe_expected_worker(task.clone(), attempt, dispatch.clone()).await,
            };
            let (result, settlement) = match observation {
                WorkerObservation::Running => {
                    if !cancelled && let Some(message) = self.check_live_attempt(&task, attempt, dispatch.as_deref()).await? {
                        diagnostic.get_or_insert(message);
                        self.offer_recovery(&task, attempt)?;
                    } else if !cancelled {
                        self.check_observed_run(&task,attempt)?;
                    }
                    diagnostic.get_or_insert_with(|| format!(
                        "Task {id}: the original worker is still running. Trackr is waiting for its result without taking control."));
                    continue;
                }
                WorkerObservation::Waiting => {
                    store::interrupt_watch(&self.database, &task, attempt)?;
                    diagnostic.get_or_insert_with(|| format!(
                        "Task {id}, attempt {attempt}: waiting for a response in the original session. No new session will open."));
                    continue;
                }
                WorkerObservation::Unknown(reason) => {
                    store::interrupt_watch(&self.database, &task, attempt)?;
                    if let Some(reason) = store::record_worker_incident(&self.database, &task, attempt,
                        store::WorkerIssue::ObservationUnknown, &reason, None, now_ms())?
                    {
                        diagnostic.get_or_insert(reason);
                        self.offer_recovery(&task, attempt)?;
                    }
                    continue;
                }
                WorkerObservation::Cleanup { runtime, phase, reason } => {
                    store::interrupt_watch(&self.database, &task, attempt)?;
                    if let Some(reason) = store::record_worker_incident(&self.database, &task, attempt,
                        store::WorkerIssue::CleanupReadback, &reason, Some((runtime, phase)), now_ms())?
                    {
                        diagnostic.get_or_insert(reason);
                        self.offer_recovery(&task, attempt)?;
                    }
                    continue;
                }
                WorkerObservation::Finished(mut result) if cancelled => {
                    result.success = false;
                    result.retry = false;
                    result.error = Some("Execution was cancelled before Trackr could verify the result. The result is saved for reference only.".into());
                    (result, Cancelled)
                }
                WorkerObservation::Finished(result) => (result, Recovered),
                WorkerObservation::Gone { before_dispatch } => {
                    if !cancelled && store::requested_watch_stop(&self.database, &task, attempt)?.is_some() {
                        if let Some(message) = store::record_worker_incident(&self.database, &task, attempt,
                            store::WorkerIssue::ObservationUnknown, "Original worker absent after a guarded stop request; retirement and prior effects are not confirmed.", None, now_ms())?
                        {
                            diagnostic.get_or_insert(message);
                        }
                        continue;
                    }
                    let lost = before_dispatch && !cancelled && task.supports_goal_report();
                    let reason = if cancelled {
                        "Execution cancelled; the original worker is gone."
                    } else if lost {
                        "The worker stopped before Trackr could send the prompt."
                    } else {
                        "The original worker is gone. Trackr couldn't verify completion or determine what changed."
                    };
                    let mut result = ExecutionResult::operational_failure(reason);
                    result.subtasks.clone_from(&task.subtasks);
                    (result, if cancelled { Cancelled } else if lost { LostBeforeDispatch } else { GoneWithUnknownEffects })
                }
            };
            // Install no executor future, lease renewal or native session ownership.
            // The temporary entry lets ordinary completion handle durable settlement
            // and SQLite backpressure with the same actor-side machinery.
            if !self.active.contains_key(&id) {
                task.execution_attempt = Some(attempt);
                let (cancellation, _) = watch::channel(cancelled);
                self.remember_active(task, ActiveKind::Automated, cancellation, None);
            }
            self.persist_completion(CompletionOwner::Task(id), PendingCompletion {
                result, received_at_ms: now_ms(), retry_at: None, persistence_error: None, settlement,
            }).await;
        }
        self.ownership_error = diagnostic;
        self.publish();
        Ok(())
    }

    fn offer_recovery(&mut self, task: &Task, attempt: Uuid) -> Result<(), QueueError> {
        if self.recovery_turn.is_none() && self.state.playing && !self.stopping.load(Ordering::Acquire) && self.progress_goals()? {
            let (cancel, receiver) = watch::channel(false);
            if let Some(turn) = self.executor.recovery_turn(task, attempt, self.wake.clone(), Cancellation(receiver))
                .map_err(QueueError::Unavailable)? {
                self.cancel_completion_check();
                self.recovery_turn = Some((cancel, tokio::spawn(turn)));
            }
        }
        Ok(())
    }

    async fn reconcile_workers_and_admissions(&mut self) {
        let result = async {
            self.progress_goals()?;
            self.reconcile_expected_workers().await?;
            if self.state.playing && !self.maintenance_held()? && !self.usage.snapshot().paused
                && !self.usage.resources.throttled() {
                self.executor.ready(self.project_id).await.map_err(QueueError::Unavailable)?;
                self.launch()?;
                if self.recovery_turn.is_none() {
                    // A stale reservation or unavailable owner is not a project-wide
                    // recovery lock. Only a turn actually admitted holds this slot.
                    for (task, attempt) in store::goal_recovery::candidates(&self.database, self.project_id)? {
                        self.offer_recovery(&task, attempt)?;
                        if self.recovery_turn.is_some() { break; }
                    }
                }
            }
            Ok::<(), QueueError>(())
        }.await;
        if let Err(error) = result {
            self.ownership_error = Some(error.to_string());
        }
        self.publish();
    }
    async fn reconcile_task_agents(&mut self) -> Result<(), QueueError> {
        let mut slots = HashSet::new();
        let mut owners = HashMap::new();
        let mut errors = Vec::new();
        for agent in store::list_managed_agents_in(&self.database, self.project_id)?.agents {
            owners.insert(agent.id, agent.paused);
            slots.insert(format!("agent:{}", agent.id));
        }
        if store::supervision::planner_owned(&self.database,self.project_id)? {return Ok(())}
        for task in store::supervision::provisioning_candidates(&self.database,self.project_id)? {
            // A paused/retired named owner grants no child provisioning.
            if task.agent_id.is_some_and(|id| owners.get(&id) != Some(&false))
                || task.agent_id.is_none()
                    && task.execution_state == crate::types::ExecutionState::Failed
                || store::native_runtime_task_deleted_in(&self.database, self.project_id, task.id)?
                || !slots.insert(task.agent_slot())
            {
                continue;
            }
            if task.execution_state == ExecutionState::Running { continue; }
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

    // Startup and Play need a complete preflight. Only the periodic scan may
    // yield to the mailbox, and only between finished ownership operations.
    async fn reconcile_managed_agents(
        &mut self,
        mut background: Option<(&mpsc::Receiver<Request>, &mut Option<Uuid>)>,
    ) -> Result<(), QueueError> {
        if maintenance::get(&self.database)?.operation_id.is_some() {
            return Ok(());
        }
        let mut errors: Vec<_> = self.reconcile_native_exits().await.err()
            .map(|error| error.to_string()).into_iter().collect();
        if crate::project_binding::require_ready(&self.database, self.project_id).is_err() {
            return if errors.is_empty() { Ok(()) } else { Err(QueueError::Unavailable(errors.join(" "))) };
        }
        let agents = store::list_managed_agents_in(&self.database, self.project_id)?.agents;
        let start = background.as_mut()
            .and_then(|(_, next)| next.take())
            .and_then(|id| agents.iter().position(|agent| agent.id == id))
            .unwrap_or(0);
        for (index, agent) in agents.into_iter().enumerate().skip(start) {
            if index != start && let Some((requests, next)) = &mut background
                && !requests.is_empty()
            {
                // Keep only the ID. A queued edit, deletion or Pause must not
                // be overwritten by a stale roster snapshot on the next pass.
                **next = Some(agent.id);
                break;
            }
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
        if playing && store::supervision::planner_owned(&self.database,self.project_id)? {
            if self.state.playing && self.supervisor.as_ref().is_some_and(supervisor::Review::owns_planner) {
                return Ok(())
            }
            return Err(QueueError::Unavailable("The workspace planner hasn't released the queue. Don't start another operation yet.".into()));
        }
        if !playing {
            store::set_playback_intent(&self.database, self.project_id, false)?;
            self.cancel_goal_review();
            self.resume_dispatch_after_review = false;
            self.review_requested = false;
            self.reject_pending_list(ExecutionError::Conflict("Orchestration stopped by Pause before planning.".into()).into());
        } else {
            if let Some(reason) = workspace_goals::review(&self.database, self.project_id)?.reason {
                return Err(workspace_goals::decision_conflict(&reason).into());
            }
            if self.pending_list.is_some() {
                return Err(ExecutionError::Conflict("Wait for Orchestrate to finish reviewing the workspace.".into()).into());
            }
            self.review_requested = true;
            self.review_failure = None;
        }
        if self.maintenance_held()? {
            self.state.playing = playing;
            if playing {
                self.reconciled_completion_error = None;
            }
            self.retry_tasks.clear();
            store::set_playback_intent(&self.database, self.project_id, playing)?;
            return Ok(());
        }
        if playing {
            crate::project_binding::require_ready(&self.database, self.project_id)?;
            self.reconcile_expected_workers().await?;
            // A valid running bridge can outlive its runtime row. Restore that
            // exact owner before project-wide recovery evaluates its provenance.
            self.reconcile_managed_agents(None).await?;
            self.executor
                .verify_project(self.project_id)
                .await
                .map_err(QueueError::Unavailable)?;
            self.reconcile_task_agents().await?;
            self.roster_error = None;
            store::set_playback_intent(&self.database, self.project_id, true)?;
        }
        self.state.playing = playing;
        if !playing {
            self.retry_tasks.clear();
            return Ok(());
        }
        self.state.error = None;
        self.reconciled_completion_error = None;
        if self
            .list_active
            .as_ref()
            .is_some_and(|active| active.handle.is_some())
            && self.executor.dispatch_paused(self.project_id)
        {
            // Resume the requested orchestration, not unrelated plain work.
            self.state.playing = false;
            store::set_playback_intent(&self.database, self.project_id, false)?;
            return Ok(());
        }
        if self
            .routing_active
            .as_ref()
            .is_some_and(|active| active.handle.is_some())
            && self.executor.dispatch_paused(self.project_id)
        {
            return Ok(());
        }
        if self.routing_active.is_some() || self.list_active.is_some() {
            return Err(ExecutionError::Conflict(
                "Wait for the current Connection operation or task list generation to finish.".into(),
            )
            .into());
        }
        let pending = routing::pending_plain_in(&self.database, self.project_id)?;
        if pending.as_ref().is_some_and(|decision| {
            decision.status != "evaluating"
                && (decision.status != "waiting" || decision.error.is_some())
        }) {
            return Err(ExecutionError::Conflict(
                "Review and resolve the pending Connection decision before selecting Play.".into(),
            )
            .into());
        }
        for active in self.active.values() {
            if active.kind != ActiveKind::PromptUserToCompleteTask && active.handle.is_none() {
                return Err(QueueError::Unavailable(
                    "Playback is paused until task cleanup finishes.".into(),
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
            self.observe_checked_decision_wait()?;
            return Ok(());
        }
        self.retry_tasks.clear();
        // Play on a submitted candidate authorizes another independent check,
        // never a blanket retry of the original failed FIFO operations.
        if !store::completion_checks::has_candidate(&self.database,self.project_id)? {
            self.retry_tasks.extend(store::list_in(&self.database, self.project_id)?
                .into_iter().filter(|task| task.native_source.is_none()
                    && task.trigger_mode.fifo_entry() && task.execution_state == ExecutionState::Failed)
                .map(|task|task.id));
        }
        if self.usage.snapshot().paused {
            return Ok(());
        }
        self.executor
            .ready(self.project_id)
            .await
            .map_err(QueueError::Unavailable)?;
        self.launch()
    }

    fn launch(&mut self) -> Result<(), QueueError> {
        if self.supervisor.as_ref().is_some_and(supervisor::Review::owns_planner) { return Ok(()); }
        if self.reconciling || self.stopping.load(Ordering::Acquire) || !self.pending_completions.is_empty() {
            return Ok(());
        }
        if !self.progress_goals()? { return Ok(()); }
        let held = self.maintenance_held()?;
        self.state.user_presence = presence::get(&self.database)?;
        if !self.state.playing
            || self.routing_active.is_some()
            || self.list_active.is_some()
            || self.usage.snapshot().paused
            || self.usage.resources.throttled()
        {
            return Ok(());
        }
        crate::project_binding::require_ready(&self.database, self.project_id)?;
        if let Some(decision) = routing::pending_plain_in(&self.database, self.project_id)? {
            if store::supervision::planner_owned(&self.database,self.project_id)? {return Ok(())}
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
        while !self.stopping.load(Ordering::Acquire) && !self.usage.resources.throttled() {
            let task = match store::claim_queue_task_in(&self.database, self.project_id, &self.retry_tasks) {
                Ok(Some(task)) => task,
                Ok(None) => {
                    self.state.idle_wait = if self.active.is_empty() {
                        store::idle::observe(&self.database,self.project_id)?
                    } else { None };
                    if !held && self.active.is_empty() { self.poll_supervisor()?; }
                    break
                }
                Err(error @ (store::StoreError::Sql(_) | store::StoreError::Io(_))) => {
                    // No dispatch without a committed claim. A store refusal
                    // inhibits admission; it is not a user Pause or a failed goal.
                    self.ownership_error = Some(format!("Claim not confirmed; waiting for reconciliation: {error}"));
                    break;
                }
                Err(error) => return Err(error.into()),
            };
            self.retry_tasks.remove(&task.id);
            self.state.idle_wait = None;
            self.launch_claimed(task)?;
        }
        Ok(())
    }

    fn launch_claimed(&mut self, task: Task) -> Result<(), QueueError> {
        if task.execution_attempt.is_none() || self.active.contains_key(&task.id) {
            return Err(store::StoreError::RunningConflict.into());
        }
        self.cancel_completion_check();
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
        self.remember_active(task, kind, cancellation, handle);
        self.publish();
        Ok(())
    }

    async fn finish_worker(&mut self, id: Uuid, result: &ExecutionResult, settlement: store::WorkerSettlement) -> Result<(), QueueError> {
        let active = self.active.get(&id).expect("admitted active worker");
        if !result.success && settlement == store::WorkerSettlement::Returned {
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
        self.finish_with_settlement(id, result, settlement)
    }

    fn finish(&mut self, id: Uuid, result: &ExecutionResult) -> Result<(), QueueError> {
        self.finish_with_settlement(id, result, store::WorkerSettlement::Returned)
    }

    fn defer_stop_settlement(&mut self, id: Uuid, attempt: Uuid) -> Result<(), QueueError> {
        let current = store::expected_workers(&self.database, self.project_id)?
            .into_iter().find(|w| w.task.id == id && w.attempt == attempt);
        match current {
            None => { self.remove_active(id); }
            Some(owner) if owner.result.as_ref().is_some_and(|r| r.cleanup_complete && r.failure_kind != FailureKind::WatchdogStopped) => {
                // Reconcile newly available terminal proof, not the denied stop.
                self.wake.notify_one();
            }
            Some(owner) => {
                self.ownership_error = store::record_worker_incident(&self.database, &owner.task, attempt,
                    store::WorkerIssue::ObservationUnknown, "The stop request didn't resolve this attempt. Trackr is waiting for a verified result and confirmation of who owns the worker.", None, now_ms())?;
            }
        }
        self.publish();
        Ok(())
    }

    fn finish_with_settlement(&mut self, id: Uuid, result: &ExecutionResult, settlement: store::WorkerSettlement) -> Result<(), QueueError> {
        self.state.user_presence = presence::get(&self.database)?;
        if !result.success || result.retry {
            self.retry_tasks.clear();
        }
        let continue_failure = !result.success
            && !result.retry
            && result.cleanup_complete
            && result.failure_kind == FailureKind::Task
            && result.goal_report.is_none()
            && self.state.user_presence.mode == UserMode::Afk;
        let Some(active) = self.active.get_mut(&id) else {
            return Ok(());
        };
        active.handle = None;
        if !result.cleanup_complete {
            if active.task.supports_goal_report() && active.interrupted.is_none() {
                active.interrupted = Some(result.clone());
            }
            let attempt = active.task.execution_attempt.ok_or(store::StoreError::RunningConflict)?;
            let reason = result.error.as_deref().unwrap_or("The original cleanup was not acknowledged.");
            self.ownership_error = store::record_worker_incident(&self.database, &active.task, attempt,
                store::WorkerIssue::CleanupIncomplete, reason, None, now_ms())?;
            self.publish();
            return Err(QueueError::Unavailable(self.ownership_error.clone().unwrap_or_else(|| reason.into())));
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
        if result.retry && result.goal_report.is_none() {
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
        let watchdog_report;
        let mut settlement = settlement;
        let reported_goal = if result.failure_kind == FailureKind::WatchdogStopped
            && settlement != store::WorkerSettlement::Cancelled
        {
            let Some(report) = store::watch_stop_report(&self.database, &active.task, expected_attempt)? else {
                return self.defer_stop_settlement(id, expected_attempt);
            };
            watchdog_report = report;
            settlement = store::WorkerSettlement::WatchdogStopped;
            Some(&watchdog_report)
        } else {
            result.goal_report.as_ref()
        };
        if !result.success && reported_goal.is_none()
            && settlement != store::WorkerSettlement::LostBeforeDispatch {
            if !continue_failure && !active.task.supports_goal_report() {
                self.state.playing = false;
            }
            self.state.error = result
                .error
                .clone()
                .or_else(|| Some("Task execution failed.".into()));
        }
        // Claim, finish, pause and every mutation are serialized by this single owner.
        let goal = reported_goal.filter(|_|active.task.supports_goal_report());
        let finished = store::settle_worker_in(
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
            if active.task.supports_goal_report() { store::AttemptGoal::Required(goal) } else { store::AttemptGoal::NotRequested },
            settlement,
        )?;
        let Some((finished, playing_at_commit)) = finished else {
            // An obsolete completion must not change playback or the current claim.
            if settlement == store::WorkerSettlement::WatchdogStopped {
                // New terminal evidence can win between native readback and
                // settlement. Do not release custody, Pause, or repeat a stop.
                return self.defer_stop_settlement(id, expected_attempt);
            }
            // Cleanup is confirmed, but this admission no longer owns the row.
            // Do not clear task-keyed executor state belonging to a newer claim.
            self.remove_active(id);
            let error = QueueError::from(store::StoreError::RunningConflict);
            self.record_error(&error);
            return Err(error);
        };
        if finished.execution_state == ExecutionState::Failed && !continue_failure
            && !matches!(settlement, store::WorkerSettlement::GoneWithUnknownEffects | store::WorkerSettlement::WatchdogStopped) {
            if active.task.supports_goal_report() {
                self.state.playing = playing_at_commit;
                if self.state.playing { self.wake.notify_one(); }
            } else if !result.success || goal.is_none() {
                self.state.playing = false;
            } else {
                self.wake.notify_one();
            }
            self.state.error.clone_from(&finished.execution_error);
            self.retry_tasks.clear();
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

    async fn persist_completion(
        &mut self,
        owner: CompletionOwner,
        mut receipt: PendingCompletion,
    ) {
        if let (CompletionOwner::Task(id), Some(detail)) = (owner, receipt.persistence_error.as_deref())
            && let Some(active) = self.active.get(&id)
            && let Some(attempt) = active.task.execution_attempt
        {
            // A still-unavailable store leaves the first diagnostic and
            // accepted result retained by the actor.
            let _ = store::record_worker_incident(&self.database, &active.task, attempt,
                store::WorkerIssue::Persistence, detail, None, now_ms());
        }
        let result = &receipt.result;
        let outcome = match owner {
            CompletionOwner::Task(id) => self.finish_worker(id, result, receipt.settlement).await,
            CompletionOwner::Routing(_) => self.finish_routing_result(result),
        };
        if let Err(error) = outcome {
            let still_owned = match owner {
                CompletionOwner::Task(id) => self.active.contains_key(&id),
                CompletionOwner::Routing(id) => self.routing_active.as_ref().is_some_and(|a| a.id == id),
            };
            let sql = match &error {
                QueueError::Store(store::StoreError::Sql(sql))
                | QueueError::Store(store::StoreError::Routing(ExecutionError::Sql(sql)))
                | QueueError::Execution(ExecutionError::Sql(sql)) => Some(sql),
                _ => None,
            };
            // SQLITE_BUSY leaves the write uncommitted even at COMMIT; dropping
            // the transaction rolls it back. Never replay other errors.
            let busy = sql.and_then(rusqlite::Error::sqlite_error_code)
                == Some(rusqlite::ErrorCode::DatabaseBusy);
            if still_owned && !result.cleanup_complete && !busy && matches!(owner, CompletionOwner::Task(_)) {
                // The durable running claim fences this lane; never renew its
                // lease, replay cancellation or turn this into a manual Pause.
                self.wake.notify_one();
            } else if still_owned && (result.cleanup_complete || busy) {
                receipt.retry_at = busy.then(|| tokio::time::Instant::now() + Duration::from_millis(250));
                receipt.persistence_error.get_or_insert_with(|| error.to_string());
                self.pending_completions.insert(owner, receipt);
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
                result, received_at_ms: now_ms(), retry_at: None, persistence_error: None,
                settlement: store::WorkerSettlement::Returned,
            },
        ).await;
    }

    fn pause_after_error(&mut self) {
        self.state.playing = false;
        self.retry_tasks.clear();
        // A failed owner stops new admission, not the remaining owners' turns.
        if self.active.is_empty() {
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
        let attempt = active.task.execution_attempt.ok_or(store::StoreError::RunningConflict)?;
        store::request_worker_cancel(&self.database, &active.task, attempt)?;
        active.cancellation.send_replace(true);
        let task = active.task.clone();
        if let Some(handle) = active.handle.take() {
            // Observe completion, but never treat completion racing cancellation as cleanup.
            active.interrupted = handle.await.ok();
        }
        let cleanup = match kind {
            ActiveKind::Automated => self.executor.cancel(task).await,
            ActiveKind::AskUser => self.executor.cancel_dialog(task).await,
            ActiveKind::PromptUserToCompleteTask => Ok(()),
        };
        if let Err(error) = cleanup {
            return self.finish(id, &ExecutionResult::cleanup_failure(error));
        }
        let active = self.active.get_mut(&id).expect("retained until cleanup commits");
        let observed = active.interrupted.get_or_insert_with(|| ExecutionResult::failure("Execution interrupted."));
        if let Some(subtasks) = self.executor.subtask_snapshot(id) {
            observed.subtasks = subtasks;
        }
        Ok(())
    }

    async fn cancel(&mut self, id: Uuid) -> Result<(), QueueError> {
        if !self.active.values().any(|active| active.id == id) {
            return Ok(());
        }
        self.cleanup_active(id).await?;
        let active = self.active.get_mut(&id).expect("retained until settlement");
        let mut observed = active.interrupted.take().expect("confirmed cleanup");
        // A turn racing cancellation is evidence, not proof the effects were
        // completed safely. Keep its first report/output but never replay it.
        observed.success = false;
        observed.cleanup_complete = true;
        observed.retry = false;
        observed.failure_kind = FailureKind::Task;
        observed.error.get_or_insert_with(|| "Execution cancelled; inspect interrupted work before retrying.".into());
        let finished = self.finish_with_settlement(id, &observed, store::WorkerSettlement::Cancelled);
        if finished.is_err() && let Some(active) = self.active.get_mut(&id) {
            active.interrupted = Some(observed);
        }
        finished
    }

    async fn delete_task(&mut self, id: Uuid) -> Result<(), QueueError> {
        let task = store::get_in(&self.database, self.project_id, id)?;
        if task.status == Status::Done {
            store::require_done_detachable_in(&self.database, &task)?;
        } else {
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
            if active.evaluation_event.is_some()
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
            self.routing_active.as_ref().map(|worker| (worker.id, worker.evaluation_event.is_none())),
        );
        let deleted_ids = match cleanup()? {
            store::CompletedCleanup::Deleted(ids) => ids,
            store::CompletedCleanup::NeedsRelease(releases) => {
                // Connection and list operations are not persisted board tasks.
                // Never drain an active consumer in order to clean its slot.
                let used = |key: &str| {
                    self.active.values().map(|active| &active.task)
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
        self.require_execution_goals()?;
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
        if self.list_active.is_some() {
            return Err(ExecutionError::Conflict(
                "A task list is being generated; wait for it to finish before starting a task.".into(),
            )
            .into());
        }
        if self.routing_active.is_some()
            || routing::pending_plain_in(&self.database, self.project_id)?.is_some()
        {
            return Err(ExecutionError::Conflict(
                "Finish the current Connection operation or resolve its pending decision before starting a task.".into(),
            )
            .into());
        }
        if let Some(active) = self.active.get(&current.id) {
            if self.pending_completions.contains_key(&CompletionOwner::Task(current.id)) {
                return Err(Self::completion_pending());
            }
            if active.kind != ActiveKind::PromptUserToCompleteTask && active.handle.is_none() {
                return Err(QueueError::Unavailable(
                    "Playback is paused until task cleanup finishes.".into(),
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
            .ready(self.project_id)
            .await
            .map_err(QueueError::Unavailable)?;
        self.require_usage_available()?;
        if let Some(id) = owned {
            self.cleanup_active(id).await?;
        }
        let interrupted = owned.and_then(|id| self.active.get(&id)?.interrupted.as_ref());
        // Cleanup and the durable claim are a single serialized request: completion cannot
        // race ahead to promote a different successor, even if the HTTP client disconnects.
        let task = match store::start_task_in(
            &self.database,
            self.project_id,
            current.id,
            predecessor.map(|task| task.id),
            expected_attempt,
            interrupted,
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
        store::set_playback_intent(&self.database, self.project_id, true)?;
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
                ExecutionError::Conflict("Question belongs to a different project".into()).into(),
            );
        }
        if question.status == QuestionStatus::Answered {
            return Ok(questions::reserve(&self.database, id, &answer)?);
        }
        answer.validate(&question)?;
        match &question.source {
            QuestionSource::Recovery { .. } => {
                let reply=questions::reserve(&self.database,id,&answer)?;
                self.wake.notify_one();
                return Ok(reply);
            }
            QuestionSource::PromptUserToCompleteTask { task_id, .. } => {
                if !self.active.values().any(|active| {
                    active.id == *task_id && active.kind == ActiveKind::PromptUserToCompleteTask
                }) {
                    return Err(ExecutionError::Conflict(
                        "This backend isn't handling the request for human input.".into(),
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
                    return Err(ExecutionError::Conflict(
                        "Bound OMP task is no longer active".into(),
                    )
                    .into());
                }
            }
            QuestionSource::Routing { .. } => {
                if self.pending_completions.keys().any(|owner| matches!(owner, CompletionOwner::Routing(_))) {
                    return Err(Self::completion_pending());
                }
                if !self.active.is_empty() || self.routing_active.is_some() {
                    return Err(ExecutionError::Conflict("Wait for the current run to finish before resolving this deferred decision.".into()).into());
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
            (QuestionSource::Routing { decision_id }, QuestionAnswer::Routing { choice }) => {
                match routing::resolve_in(
                    &self.database,
                    self.project_id,
                    decision_id,
                    &choice,
                    false,
                ) {
                    Ok(_) => {
                        let result = self.launch();
                        self.publish();
                        result
                    }
                    Err(error) => Err(error.into()),
                }
            }
            _ => Err(ExecutionError::Validation("Answer kind does not match source".into()).into()),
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
            ExecutionError::Conflict("Source transition did not commit its question receipt".into())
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
                ExecutionError::Conflict("Human activation is no longer active".into()).into(),
            );
        }
        let result = match outcome {
            HumanOutcome::Finished => ExecutionResult::success(
                response
                    .map(|response| format!("Completed by the user.\n\n{response}"))
                    .unwrap_or_else(|| "Completed by the user.".into()),
            ),
            HumanOutcome::CannotComplete => ExecutionResult::retry(
                response
                    .map(|response| {
                        format!("The user reported that the task cannot be completed: {response}")
                    })
                    .unwrap_or_else(|| {
                        "The user reported that the task cannot be completed.".into()
                    }),
            ),
        };
        self.finish(id, &result)
    }

    async fn require_live_model(project: &Project, selector: &str) -> Result<(), QueueError> {
        let cwd = std::path::Path::new(project.workspace_binding.cwd.as_deref().expect("ready cwd"));
        let source = Herdr::new(cwd.to_owned()).for_endpoint(
            project.workspace_binding.endpoint.as_deref().expect("ready endpoint"))?;
        let catalog = crate::model_catalog::discover_for(&source, Some(cwd), None)
            .await
            .map_err(QueueError::Unavailable)?;
        if !catalog["models"].as_array().is_some_and(|models|
            models.iter().any(|model| model["selector"].as_str() == Some(selector)))
        {
            return Err(store::StoreError::from(crate::types::ValidationError::new(
                "Choose a model available with your credentials. Use its exact selector from /api/models.",
            )).into());
        }
        Ok(())
    }

    async fn create_managed_agent(
        &self,
        input: CreateManagedAgent,
        herdr: Herdr,
        native: Option<Box<NativeCreation>>,
    ) -> Result<ManagedAgent, QueueError> {
        self.require_admission()?;
        let input = input.normalize().map_err(store::StoreError::from)?;
        let project = if let Some(native) = &native {
            let current = crate::project_binding::require_ready(&self.database, self.project_id)?;
            if current.id != native.0.project.id || current.workspace_binding != native.0.project.workspace_binding
                || !native.0.editor.available() {
                return Err(QueueError::Unavailable("The workspace changed or its editor disconnected before launch.".into()));
            }
            current
        } else {
            let project = crate::project_binding::authorize(&self.database, &herdr, self.project_id).await?;
            crate::project_binding::require_agent_creation_source(&herdr, &project.workspace_binding).await?;
            project
        };
        // Refuse a full roster even when the external model catalog is offline.
        // The insert rechecks under BEGIN IMMEDIATE after discovery.
        store::require_agent_capacity_in(&self.database, self.project_id)?;
        Self::require_live_model(&project, &input.model).await?;
        let agent = store::insert_managed_agent(&self.database, self.project_id, input, native.as_ref().map(|_| &project.workspace_binding))?;
        let provision = if let Some(native) = native {
            let (launch, executor) = *native;
            executor.provision_native_launch(&agent, &launch, herdr).await
        } else {
            self.executor.provision_managed_agent(agent.clone()).await
        };
        if let Err(error) = provision {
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
    ) -> Result<(CreateTaskList, u64), QueueError> {
        self.require_admission()?;
        let mut input = input.normalize().map_err(store::StoreError::from)?;
        let review = workspace_goals::review(&self.database, self.project_id)?;
        if input.expected_goals_revision != review.revision {
            return Err(store::StoreError::ProjectConflict("Workspace goals changed. Reopen Orchestrate before saving again.".into()).into());
        }
        if let Some(reason) = review.reason { return Err(workspace_goals::decision_conflict(&reason).into()); }
        if self.pending_list.is_some() {
            return Err(ExecutionError::Conflict("Another Orchestrate request is waiting for goals review.".into()).into());
        }
        crate::project_binding::authorize(&self.database, &herdr, self.project_id).await?;
        self.require_usage_available()?;
        self.state.playing = false;
        if !self.active.values().any(|active| {
            matches!(
                active.kind,
                ActiveKind::PromptUserToCompleteTask | ActiveKind::AskUser
            )
        }) {
            self.executor.set_dispatch_paused(self.project_id, true);
        }
        self.publish();
        if !self.active.is_empty() || self.list_active.is_some() {
            return Err(QueueError::Unavailable(
                "Playback is paused. Wait for the active task to finish before creating a list."
                    .into(),
            ));
        }
        if self.routing_active.is_some()
            || routing::pending_plain_in(&self.database, self.project_id)?.is_some()
        {
            return Err(ExecutionError::Conflict(
                "Finish the current Connection operation or resolve its pending decision before creating a task list.".into(),
            )
            .into());
        }
        self.executor
            .ready(self.project_id)
            .await
            .map_err(QueueError::Unavailable)?;
        let project = crate::project_binding::require_ready(&self.database, self.project_id)?;
        input.space_id = project
            .workspace_binding
            .workspace_id
            .expect("ready workspace");
        input.space_name = project.workspace_binding.observed_name;
        self.require_usage_available()?;
        self.require_admission()?;
        let saved = workspace_goals::save(&self.database, self.project_id, UpdateProjectGoals {
            goals: std::mem::take(&mut input.goals), expected_revision: input.expected_goals_revision,
        }, Some(project.workspace_binding.revision))?;
        input.expected_goals_revision = saved.revision;
        self.review_requested = true;
        self.review_failure = None;
        self.resume_dispatch_after_review = false;
        Ok((input, project.workspace_binding.revision))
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
        let active = self.list_active.as_ref().expect("finishing list");
        if *active.cancellation.borrow()
            || active.goals_revision != workspace_goals::review(&self.database, self.project_id)?.revision {
            return Err(store::StoreError::ProjectConflict("Workspace goals changed or planning was cancelled. Trackr discarded the generated list.".into()).into());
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
        if let Err(error) = store::insert_generated_in(&self.database, self.project_id, active.binding_revision, active.goals_revision, &prepared) {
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

    async fn reorder(&mut self, input: ReorderTasks) -> Result<TaskList, QueueError> {
        let revision = if let Some(mv) = &input.lane_move {
            self.require_admission()?;
            if self.active.values().any(|active| active.id == mv.task_id) {
                return Err(store::StoreError::RunningConflict.into());
            }
            let project = store::lane_move_scope_in(&self.database, self.project_id, &input, mv)?;
            Self::require_live_model(&project, &mv.model).await?;
            // No native provisioning or release here. Nothing on the board or in
            // an agent session has changed while the catalog lookup was in flight.
            self.require_admission()?;
            Some(project.workspace_binding.revision)
        } else {
            None
        };
        let snapshot = store::reorder_in(&self.database, self.project_id, revision, input)?;
        if let Err(error) = self.launch() {
            self.record_error(&error);
        }
        Ok(snapshot)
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

    async fn shutdown(&mut self) -> Result<(), QueueError> {
        // Shutdown disarms this actor, not the user's durable Play intent.
        self.state.playing = false;
        self.review_requested = false;
        self.cancel_goal_review();
        self.reject_pending_list(stopped());
        if let Some(playback) = &mut self.playback {
            playback.set_playing(false);
        }
        self.publish();
        let recovery = self.recovery_turn.take().map(|(cancel, owner)| {
            cancel.send_replace(true);
            owner
        });
        // Signal every owner before awaiting any one cleanup, so an unresponsive
        // task cannot leave its independent peers running during shutdown.
        for active in self.active.values() {
            let attempt = active.task.execution_attempt.ok_or(store::StoreError::RunningConflict)?;
            if !self.pending_completions.contains_key(&CompletionOwner::Task(active.id)) {
                store::request_worker_cancel(&self.database, &active.task, attempt)?;
            }
            active.cancellation.send_replace(true);
        }
        if let Some(review) = self.goal_review.take() { let _ = review.handle.await; }
        if let Some(review) = self.supervisor.take() { let _ = review.handle.await; }
        if let Some(owner) = recovery { let _ = owner.await; }
        // Drain accepted results, not a second execution. A still-blocked
        // write fails shutdown rather than pretending the attempt was cancelled.
        let retryable: Vec<_> = self.pending_completions.iter()
            .filter_map(|(&owner, receipt)| Some((owner, receipt.retry_at?)))
            .collect();
        for (owner, when) in retryable {
            tokio::time::sleep_until(when).await;
            let receipt = self.pending_completions.remove(&owner).expect("shutdown receipt");
            self.persist_completion(owner, receipt).await;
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
            store::supervision::planner_closed(&self.database,Some(self.project_id))?;
        } else if !self.stopping.load(Ordering::Acquire) {
            // Project removal must close its constituents. On whole-backend
            // exit, ProjectQueues calls close once after *all* actors drain.
            self.executor
                .close_project(self.project_id)
                .await
                .map_err(QueueError::Unavailable)?;
            store::supervision::planner_closed(&self.database,Some(self.project_id))?;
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

    fn restore_admission_authority(&mut self, recover: bool) -> Result<bool, QueueError> {
        let roster = store::list_managed_agents_in(&self.database, self.project_id)?;
        let held = self.maintenance_held()?;
        self.state.user_presence = presence::get(&self.database)?;
        if self.ownership_error.is_some() || self.state.error.is_some() {
            self.state.error = store::list_in(&self.database, self.project_id)?.into_iter()
                .find(|t| t.native_source.is_none() && t.status == Status::Doing && t.execution_state == ExecutionState::Failed)
                .and_then(|t| t.execution_error);
        }
        if recover {
            routing::recover_in(&self.database, self.project_id)?;
            self.state.playing = store::playback_intent(&self.database, self.project_id)?;
        }
        if store::supervision::planner_owned(&self.database,self.project_id)? {
            self.state.error=Some("Trackr couldn't verify who owns the workspace planner. Confirm that it has shut down before starting other work.".into());
        }
        let goals = workspace_goals::review(&self.database, self.project_id)?;
        self.review_requested = self.state.playing || goals.revision != 0;
        if goals.decision_required && self.state.playing {
            store::set_playback_intent(&self.database, self.project_id, false)?;
            self.state.playing = false;
        }
        for agent in roster.agents {
            self.executor.set_agent_paused(self.project_id, agent.id, agent.paused);
        }
        Ok(held)
    }

    async fn run(mut self, mut receiver: mpsc::Receiver<Request>, recover: bool) {
        let period = Duration::from_secs(5 * 60);
        let mut worker_check = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        worker_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let wake = self.wake.clone();
        // A temporary startup read failure must not orphan an actor in the
        // project registry. No worker operations until durable gates reload.
        let held = loop {
            match self.restore_admission_authority(recover) {
                Ok(held) => break held,
                Err(error) => {
                    self.state.error = None;
                    self.ownership_error = Some(format!("Startup admission held; waiting for authority readback: {error}"));
                    self.publish();
                }
            }
            loop {
                tokio::select! {
                    _ = worker_check.tick() => break,
                    _ = wake.notified() => break,
                    request = receiver.recv() => match request {
                        None => return,
                        Some(Request::Playing(false, reply)) => {
                            // Pause may be durable even when another authority (e.g. routing) is unreadable.
                            let result = store::set_playback_intent(&self.database, self.project_id, false);
                            self.executor.set_dispatch_paused(self.project_id, true);
                            let _ = reply.send(result.map(|()| self.state_snapshot()).map_err(Into::into));
                        }
                        Some(request) => request.reject(QueueError::Unavailable(
                            self.ownership_error.clone().expect("startup held"))),
                    }
                }
            }
        };
        self.ownership_error = None;
        self.publish();
        let mut resource_changes = self.usage.resources.subscribe();
        let mut recoveries = resource_changes.borrow().recoveries;
        let can_dispatch = self.progress_goals().unwrap_or_else(|error| {
            self.ownership_error = Some(error.to_string());
            false
        });
        if recover {
            self.resume_dispatch_after_review = self.state.playing && !can_dispatch;
            self.executor.set_dispatch_paused(self.project_id, !self.state.playing || !can_dispatch);
            if let Err(error) = self.reconcile_expected_workers().await {
                self.ownership_error = Some(error.to_string());
            }
            if !held && !self.stopping.load(Ordering::Acquire) {
                // Maintenance restart does not recreate agents or replay reservations.
                if let Err(error) = self.executor.ready(self.project_id).await {
                    self.roster_error = Some(error);
                } else if let Err(error) = self.reconcile_managed_agents(None).await {
                    self.roster_error = Some(error.to_string());
                } else if let Err(error) = self.reconcile_task_agents().await {
                    self.roster_error = Some(error.to_string());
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
            self.reconcile_workers_and_admissions().await;
        }
        let mut usage_changes = self.usage.subscribe();
        let mut usage_open = true;
        let mut roster_check = tokio::time::interval(Duration::from_secs(5));
        let mut next_owner = None;
        let mut receipt_check = tokio::time::interval(Duration::from_millis(250));
        receipt_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            self.sync_playback_inhibition();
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
            let review_finished = async {
                match &mut self.goal_review {
                    Some(review) => (&mut review.handle).await,
                    None => std::future::pending().await,
                }
            };
            let supervisor_finished = async {
                match &mut self.supervisor {
                    Some(review) => (&mut review.handle).await,
                    None => std::future::pending().await,
                }
            };
            let owner_finished = async {
                match self.recovery_turn.as_mut() {
                    Some((_, handle)) => handle.await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                result = supervisor_finished => {
                    self.finish_supervisor(result).await;
                }
                result = review_finished => {
                    let result = result.unwrap_or_else(|error| Err(format!("Workspace goals reviewer interrupted: {error}")));
                    if let Err(error) = self.complete_goal_review(result) {
                        self.reject_pending_list(QueueError::Unavailable(error.to_string()));
                        self.record_error(&error);
                    }
                }
                result = owner_finished => {
                    self.recovery_turn = None;
                    if let Err(error) = result.unwrap_or_else(|_| Err("Recovery owner interrupted; original incident retained.".into())) {
                        self.ownership_error = Some(error);
                        self.publish();
                    }
                    self.wake.notify_one();
                }
                owner = completion_wake => {
                    let receipt = self.pending_completions.remove(&owner).expect("scheduled receipt");
                    self.persist_completion(owner, receipt).await;
                }
                _ = worker_check.tick(), if !self.stopping.load(Ordering::Acquire) => {
                    // Bounded provider retry while requested; unrelated wakes
                    // and telemetry samples never spin up repeated model calls.
                    self.review_failure = None;
                    self.reconcile_workers_and_admissions().await;
                }
                _ = wake.notified(), if !self.stopping.load(Ordering::Acquire) => {
                    self.reconcile_workers_and_admissions().await;
                }
                _ = receipt_check.tick(), if !self.receipt_watches.is_empty() && !self.stopping.load(Ordering::Acquire) => {
                    if self.receipt_watches.iter().any(|(path, stamp)| receipt_stamp(path) != *stamp) {
                        self.reconcile_workers_and_admissions().await;
                    }
                }
                _ = roster_check.tick(), if !self.stopping.load(Ordering::Acquire) && receiver.is_empty() => {
                    // Repair diagnoses native membership without toggling Play.
                    let error = self.reconcile_managed_agents(Some((&receiver, &mut next_owner)))
                        .await.err().map(|error| error.to_string());
                    // Skip still leaves an overdue tick immediately ready after
                    // a slow scan. Give controls and completions a full window.
                    roster_check.reset();
                    if (next_owner.is_none() || error.is_some()) && error != self.roster_error {
                        self.roster_error = error;
                        self.publish();
                    }
                    if let Err(error) = self.poll_supervisor() {
                        self.state.error = Some(format!("Workspace progress check held: {error}"));
                        self.publish();
                    }
                }
                result = list_finished => {
                    self.finish_list_operation(result.unwrap_or_else(|_| {
                        ExecutionResult::cleanup_failure("Orchestrator stopped unexpectedly; ownership retained")
                    }), None).await;
                }
                _ = resource_changes.changed() => {
                    let recovered = resource_changes.borrow_and_update().recoveries;
                    if recovered != recoveries {
                        recoveries = recovered;
                        self.reconcile_workers_and_admissions().await;
                    } else if self.usage.resources.throttled() && !self.active.is_empty() {
                        if let Err(error) = self.interrupt_active_watches() {
                            self.ownership_error = Some(error.to_string());
                            self.publish();
                        }
                    }
                }
                changed = usage_changes.changed(), if usage_open => {
                    let quota_released = self.state.usage.paused && !self.usage.snapshot().paused;
                    if self.usage.snapshot().paused {
                        self.cancel_supervisor();
                        if !self.state.usage.paused && let Err(error)=store::supervision::suspend_idle(&self.database,self.project_id) {
                            self.ownership_error=Some(error.to_string());
                        }
                    }
                    if !self.state.usage.paused && self.usage.snapshot().paused
                        && let Err(error) = self.interrupt_active_watches()
                    {
                        self.ownership_error = Some(error.to_string());
                    }
                    usage_open = changed.is_ok();
                    self.publish();
                    // A usage telemetry sample cannot launch an idle, paused project.
                    if quota_released {
                        self.reconcile_workers_and_admissions().await;
                    } else if self.state.playing {
                        if let Err(error) = self.launch() { self.record_error(&error); }
                    }
                }
                result = routing_finished => {
                    let result = result.unwrap_or_else(|_| ExecutionResult::cleanup_failure("Connection executor stopped unexpectedly; ownership retained"));
                    let active = self.routing_active.as_mut().expect("polled Connection");
                    active.handle = None;
                    let owner = CompletionOwner::Routing(active.id);
                    self.accept_completion(owner, result).await;
                }
                (id, result) = finished => {
                    let worker_lost = result.is_err();
                    let result = result.unwrap_or_else(|_| ExecutionResult::cleanup_failure("The task executor stopped unexpectedly. Trackr is waiting to verify the original worker's status."));
                    self.active.get_mut(&id).expect("polled task").handle = None;
                    if worker_lost {
                        self.active.get_mut(&id).expect("polled task").interrupted = Some(result);
                        self.reconcile_workers_and_admissions().await;
                    } else {
                        self.accept_completion(CompletionOwner::Task(id), result).await;
                    }
                }
                request = receiver.recv() => {
                    match request {
                        Some(request) if self.stopping.load(Ordering::Acquire)
                            && !matches!(&request, Request::Shutdown(_)) => request.reject(stopped()),
                        Some(Request::MaintenanceChanged(reply)) => {
                            let result = self.maintenance_changed().await;
                            let _ = reply.send(result);
                        }
                        Some(Request::PresenceChanged(reply)) => {
                            let result = self.presence_changed().await;
                            if let Err(error) = &result { self.record_error(error); }
                            let _ = reply.send(result);
                        }
                        Some(Request::SetGoals(input, reply)) => { let _ = reply.send(self.set_goals(input)); }
                        Some(Request::SubmitCompletionCandidate(input, reply)) => {
                            let changed = input.expected_candidate_sha256.as_ref() != Some(&input.candidate_sha256);
                            let result = store::completion_checks::submit(&self.database, self.project_id, input);
                            if result.is_ok() && changed {
                                self.cancel_supervisor();
                                self.retry_tasks.clear();
                                if let Err(error) = self.reconsider_candidate() {
                                    self.state.error = Some(format!("Completion check held: {error}"));
                                    self.publish();
                                }
                            }
                            let _ = reply.send(result.map_err(QueueError::from));
                        }
                        Some(Request::Playing(playing, reply)) => {
                            // Protect an existing human wait, not a new dialogue
                            // that Play must admit before its first question.
                            let human_waiting = self.active.values().any(|active| {
                                matches!(active.kind, ActiveKind::PromptUserToCompleteTask | ActiveKind::AskUser)
                            });
                            let result = self.play(playing).await.and_then(|()| {
                                let allow = !playing || self.progress_goals()?;
                                if !human_waiting {
                                    self.resume_dispatch_after_review = playing && !allow;
                                    self.executor.set_dispatch_paused(self.project_id, !playing || !allow);
                                }
                                Ok(())
                            });
                            if let Err(error) = &result
                                && (!playing || self.pending_completions.is_empty())
                                && !(playing && matches!(error, QueueError::Store(store::StoreError::ProjectConflict(_)))
                                    && workspace_goals::review(&self.database, self.project_id).is_ok_and(|r| r.decision_required))
                            {
                                self.record_error(error);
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
                            let result = self.reorder(input).await;
                            let _ = reply.send(result);
                        }
                        Some(Request::Update(id, input, herdr, reply)) => { let result = self.update(id, input, herdr).await; let _ = reply.send(result); }
                        Some(Request::GenerateList(input, herdr, reply)) => {
                            match self.prepare_list(input, herdr).await {
                                Ok((input, binding_revision)) => {
                                    self.pending_list = Some(PendingList { input, binding_revision, reply });
                                    if let Err(error) = self.progress_goals() { self.reject_pending_list(error); }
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
                        Some(Request::CreateManagedAgent(input, herdr, native, reply)) => { let result = self.create_managed_agent(input, herdr, native).await; let _ = reply.send(result); }
                        Some(Request::UpdateManagedAgent(id, input, reply)) => { let result = self.update_managed_agent(id, input).await; let _ = reply.send(result); }
                        Some(Request::ControlManagedAgent(id, input, reply)) => { let result = self.control_managed_agent(id, input); let _ = reply.send(result); }
                        Some(Request::DeleteManagedAgent(id, reply)) => { let result = self.delete_managed_agent(id).await; let _ = reply.send(result); }
                        Some(Request::DeleteOwnedRuntime(slot, runtime, reply)) => { let result = self.delete_owned_runtime(slot, runtime).await; let _ = reply.send(result); }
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

    struct ReviewCall {
        goals: ProjectGoals,
        cancel: Cancellation,
        result: oneshot::Sender<WorkspaceGoalOutcome>,
    }

    struct GoalProbe(mpsc::UnboundedSender<ReviewCall>);
    impl TaskExecutor for GoalProbe {
        fn ready(&self, _: Uuid) -> CloseFuture { Box::pin(async { Ok(()) }) }
        fn execute(&self, _: Task, _: Cancellation) -> ExecutionFuture { panic!("unreviewed execution") }
        fn cancel(&self, _: Task) -> CloseFuture { Box::pin(async { Ok(()) }) }
        fn close(&self) -> CloseFuture { Box::pin(async { Ok(()) }) }
        fn review_workspace_goals(&self, _: Uuid, goals: ProjectGoals, _: Option<String>, cancel: Cancellation) -> WorkspaceGoalFuture {
            // Return even late/cancelled results: the queue, not the provider,
            // is responsible for rejecting a superseded authority.
            let (result, answer) = oneshot::channel();
            assert!(self.0.send(ReviewCall { goals, cancel, result }).is_ok());
            Box::pin(async move { answer.await.map_err(|_| "test review disconnected".into()) })
        }
    }

    async fn review_call(rx: &mut mpsc::UnboundedReceiver<ReviewCall>) -> ReviewCall {
        tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn goals_pause_fences_late_reviews_and_rewrite_never_resumes() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("goals.sqlite");
        store::test_initialize(&db).unwrap();
        let task = store::create(&db, input("Implement parser")).unwrap();
        let other = store::test_create_project(&db, "Separate".into()).unwrap().id;
        store::set_playback_intent(&db, other, true).unwrap();
        let project = task.project_id;
        let update = |goals: &str, expected_revision| UpdateProjectGoals { goals: goals.into(), expected_revision };
        store::set_project_goals(&db, project, update("first", 0)).unwrap();
        let (tx, mut calls) = mpsc::unbounded_channel();
        let executor = Arc::new(GoalProbe(tx));
        let queue = QueueRunner::new(db.clone(), executor.clone(), UsageGuard::disabled());
        let first = review_call(&mut calls).await;
        assert_eq!(first.goals.revision, 1);
        queue.set_playing(true).await.unwrap();
        assert!(store::claim_task(&db, false).unwrap().is_none());
        queue.set_goals(update("second", 1)).await.unwrap();
        assert!(first.cancel.is_cancelled());
        first.result.send(WorkspaceGoalOutcome::Invalid("late old goals".into())).unwrap();
        let second = review_call(&mut calls).await;
        assert_eq!(second.goals.revision, 2);
        queue.set_playing(false).await.unwrap();
        assert!(second.cancel.is_cancelled());
        second.result.send(WorkspaceGoalOutcome::Invalid("late after Pause".into())).unwrap();
        queue.set_playing(true).await.unwrap();
        let current = review_call(&mut calls).await;
        assert_eq!(current.goals.revision, 2);
        current.result.send(WorkspaceGoalOutcome::Invalid("unrelated to parser".into())).unwrap();
        wait_queue(&queue, |state| !state.playing && workspace_goals::review(&db, project).unwrap().decision_required).await;
        assert!(!store::playback_intent(&db, project).unwrap());
        assert!(store::playback_intent(&db, other).unwrap());
        assert_eq!(store::get(&db, task.id).unwrap().status, Status::Todo);
        assert!(queue.set_playing(true).await.is_err());
        assert!(queue.set_goals(update(" SECOND ", 2)).await.is_err());
        assert!(queue.set_goals(update("different", 1)).await.is_err());
        queue.shutdown().await.unwrap();

        let queue = QueueRunner::new(db.clone(), executor.clone(), UsageGuard::disabled());
        let review = workspace_goals::review(&db, project).unwrap();
        assert_eq!(review.reason.as_deref(), Some("unrelated to parser"));
        assert_eq!(review.revision, 2);
        assert!(!queue.set_playing(false).await.unwrap().playing);
        assert!(calls.try_recv().is_err());
        let saved = queue.set_goals(update("  \n", 2)).await.unwrap();
        let infer = review_call(&mut calls).await;
        assert_eq!(infer.goals, saved);
        infer.result.send(WorkspaceGoalOutcome::Inferred("Build a parser".into())).unwrap();
        wait_queue(&queue, |_| workspace_goals::review(&db, project).unwrap().revision == 4).await;
        assert_eq!(store::project_goals(&db, project).unwrap().goals, "Build a parser");
        assert!(!queue.state().await.playing);
        assert!(!store::playback_intent(&db, project).unwrap());
        queue.shutdown().await.unwrap();
        let queue = QueueRunner::new(db.clone(), executor, UsageGuard::disabled());
        queue.set_playing(false).await.unwrap();
        assert!(calls.try_recv().is_err(), "accepted revision reviewed again after restart");
        queue.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn saved_blank_waits_for_graph_then_autofills_while_paused() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("blank.sqlite");
        store::test_initialize(&db).unwrap();
        let (tx, mut calls) = mpsc::unbounded_channel();
        let queue = QueueRunner::new(db.clone(), Arc::new(GoalProbe(tx)), UsageGuard::disabled());
        let saved = queue.set_goals(UpdateProjectGoals { goals: String::new(), expected_revision: 0 }).await.unwrap();
        assert_eq!(saved.revision, 1);
        let stale_request = serde_json::from_value(serde_json::json!({"goals":"stale","expected_goals_revision":0,
            "model":"provider/model","task_type_preferences":{"agentic_loop":0,"prompt_user_to_complete_task":0,"ask_user":1}})).unwrap();
        assert!(matches!(queue.generate_list(stale_request, Herdr::new(dir.path().into())).await,
            Err(QueueError::Store(store::StoreError::ProjectConflict(_)))));
        assert!(calls.try_recv().is_err(), "no model dispatch without graph evidence");
        let task = queue.create(input("Prepare migration"), Herdr::new(dir.path().into())).await.unwrap();
        let infer = review_call(&mut calls).await;
        assert_eq!(infer.goals, saved);
        infer.result.send(WorkspaceGoalOutcome::Inferred("Prepare migration".into())).unwrap();
        wait_queue(&queue, |_| workspace_goals::review(&db, task.project_id).unwrap().revision == 2).await;
        assert!(!queue.state().await.playing);
        assert!(!store::playback_intent(&db, task.project_id).unwrap());
        queue.shutdown().await.unwrap();
    }

    #[test]
    fn goals_inference_is_fenced_by_graph_and_revision_and_never_restores_old_text() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("evidence.sqlite");
        store::test_initialize(&db).unwrap();
        let project = crate::types::DEFAULT_PROJECT_ID;
        let binding = crate::project_binding::require_ready(&db, project).unwrap().workspace_binding.revision;
        let save = |text: &str, revision, orchestrating: bool| workspace_goals::save(&db, project,
            UpdateProjectGoals { goals: text.into(), expected_revision: revision }, orchestrating.then_some(binding));
        save("Original", 0, false).unwrap();
        save("", 1, false).unwrap();
        assert!(!workspace_goals::snapshot(&db, project).unwrap().needs_review());
        store::create(&db, input("Build parser")).unwrap();
        let snapshot = || workspace_goals::snapshot(&db, project).unwrap();
        let first = snapshot().stamp;
        assert!(workspace_goals::finish(&db, project, first, &WorkspaceGoalOutcome::NoEvidence).unwrap());
        assert!(!snapshot().needs_review());
        store::create(&db, input("Verify parser")).unwrap();
        assert!(snapshot().needs_review());
        assert!(!workspace_goals::finish(&db, project, first, &WorkspaceGoalOutcome::Inferred("stale".into())).unwrap());
        let current = snapshot().stamp;
        let authored = " \nBuild and verify parser ";
        save(authored, 2, true).unwrap();
        assert!(!workspace_goals::finish(&db, project, current, &WorkspaceGoalOutcome::Inferred("late inference".into())).unwrap());
        assert!(workspace_goals::finish(&db, project, snapshot().stamp, &WorkspaceGoalOutcome::Valid).unwrap());
        assert_eq!(save(authored, 3, true).unwrap().revision, 3);
        assert!(save("stale", 2, true).is_err());
        assert_eq!(store::project_goals(&db, project).unwrap().goals, authored);
        assert!(!snapshot().needs_review());
    }

    struct NativeOwnershipTripwire;

    impl TaskExecutor for NativeOwnershipTripwire {
        fn ready(&self, _: Uuid) -> CloseFuture {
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
        fn ready(&self, _: Uuid) -> CloseFuture {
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
        fn ready(&self, _: Uuid) -> CloseFuture {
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
        } = saved.configuration.options[0].target;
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
            .ok_or_else(|| ExecutionError::Conflict("No active human question".into()))?;
        queue.answer_question(question.id, answer).await?;
        Ok(store::get_in(database, question.project_id.unwrap(), task)?)
    }

    struct Controlled {
        release: Arc<Notify>,
        stopped: Arc<Notify>,
    }
    impl TaskExecutor for Controlled {
        fn ready(&self, _: Uuid) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn execute(&self, _task: Task, mut cancellation: Cancellation) -> ExecutionFuture {
            let release = self.release.clone();
            let stopped = self.stopped.clone();
            Box::pin(async move {
                tokio::select! { _ = release.notified() => ExecutionResult::verified_fixture("done"), _ = cancellation.cancelled() => {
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
        fn ready(&self, _: Uuid) -> CloseFuture {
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
        worker_observations: std::sync::Mutex<HashMap<(Uuid, Uuid, Uuid), WorkerObservation>>,
        worker_reads: std::sync::atomic::AtomicUsize,
    }

    impl TaskExecutor for ObservedExecutor {
        fn observe_expected_worker(&self, task: Task, attempt: Uuid, _dispatch: Option<String>) -> WorkerObservationFuture {
            self.worker_reads.fetch_add(1, Ordering::Relaxed);
            let observation = self.worker_observations.lock().unwrap()
                .get(&(task.project_id, task.id, attempt)).cloned()
                .unwrap_or_else(|| WorkerObservation::Unknown("Injected unavailable worker source".into()));
            Box::pin(async move { observation })
        }
        fn reconcile_managed_agent(&self, agent: ManagedAgent) -> RosterFuture {
            let observation = *self.missing_root.lock().unwrap();
            Box::pin(async move { Ok(observation.filter(|(owner, _)| *owner == agent.id).map(|(_, rev)| rev)) })
        }
        fn force_release_slot(&self, _project: Uuid, _slot: String, _runtime: Uuid) -> CloseFuture {
            self.ready(_project)
        }
        fn provision_managed_agent(&self, _agent: ManagedAgent) -> CloseFuture {
            self.ready(_agent.project_id)
        }
        fn release_managed_agent(&self, _project: Uuid, _owner: Uuid) -> CloseFuture {
            self.ready(_project)
        }
        fn ready(&self, _: Uuid) -> CloseFuture {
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
                    _ = released => ExecutionResult::verified_fixture("completed"),
                    // A successful result racing cancellation must not advance the queue.
                    _ = cancellation.cancelled() => ExecutionResult::verified_fixture("racing completion"),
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
                        .with_generated_tasks(vec![input(&request.goals)]),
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

    #[tokio::test(start_paused = true)]
    async fn slow_roster_yields_to_pause_and_parallelism_then_resumes_at_next_owner() {
        struct SlowRoster(mpsc::UnboundedSender<(Uuid, oneshot::Sender<()>)>);
        impl TaskExecutor for SlowRoster {
            fn ready(&self, _: Uuid) -> CloseFuture { Box::pin(async { Ok(()) }) }
            fn execute(&self, _: Task, _: Cancellation) -> ExecutionFuture { panic!("no tasks") }
            fn cancel(&self, _: Task) -> CloseFuture { Box::pin(async { Ok(()) }) }
            fn close(&self) -> CloseFuture { Box::pin(async { Ok(()) }) }
            fn reconcile_managed_agent(&self, agent: ManagedAgent) -> RosterFuture {
                let (release, wait) = oneshot::channel();
                self.0.send((agent.id, release)).unwrap();
                Box::pin(async move { wait.await.unwrap(); Ok(None) })
            }
        }

        let dir = tempdir().unwrap();
        let db = dir.path().join("slow-roster.sqlite3");
        store::test_initialize(&db).unwrap();
        let project = crate::types::DEFAULT_PROJECT_ID;
        for name in ["One", "Two"] {
            store::create_managed_agent_in(&db, project, CreateManagedAgent {
                name: name.into(), model: "provider/model".into(), color: "#89b4fa".into(),
            }).unwrap();
        }
        store::set_playback_intent(&db, project, true).unwrap();
        let (tx, mut checks) = mpsc::unbounded_channel();
        let runner = QueueRunner::new(db.clone(), Arc::new(SlowRoster(tx)), UsageGuard::disabled());
        // Startup must still check both owners before admitting work.
        for _ in 0..2 { checks.recv().await.unwrap().1.send(()).unwrap(); }
        let (first, release) = checks.recv().await.unwrap();
        assert!(runner.state().await.playing);
        tokio::time::advance(Duration::from_secs(18)).await;
        let (pause, paused) = oneshot::channel();
        let (cap, changed) = oneshot::channel();
        runner.requests.send(Request::Playing(false, pause)).await.unwrap();
        runner.requests.send(Request::Parallelism(ProjectParallelism { max_parallel_tasks: 6 }, cap)).await.unwrap();
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            assert!(!paused.await.unwrap().unwrap().playing);
            assert_eq!(changed.await.unwrap().unwrap().max_parallel_tasks, 6);
        }).await.expect("controls must not wait for the second owner");
        assert!(!store::playback_intent(&db, project).unwrap());
        assert!(tokio::time::timeout(Duration::from_secs(1), checks.recv()).await.is_err());
        let (next, release) = tokio::time::timeout(Duration::from_secs(5), checks.recv()).await.unwrap().unwrap();
        assert_ne!(next, first);
        release.send(()).unwrap();
        runner.shutdown().await.unwrap();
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
                worker_observations: Default::default(),
                worker_reads: Default::default(),
            }),
            receiver,
        )
    }

    #[tokio::test]
    async fn expected_worker_missing_wake_recovers_once_under_maintenance_and_quota() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("expected.sqlite");
        store::test_initialize(&db).unwrap();
        let task = store::create(&db, input("Claim lost before dispatch")).unwrap();
        // This injected executor cannot authenticate a diagnostic readback.
        // Its unsupported success cannot release same-owner work; an independent
        // lane, however, must still be able to advance on the armed project.
        let next = independent_task(&db, "Exactly one independent next", "other-owner");
        let later = store::create(&db, input("Later")).unwrap();
        let other = store::test_create_project(&db, "Manual board".into()).unwrap();
        let manual = store::create_in(&db, other.id, input("Manual Doing")).unwrap();
        store::set_status_in(&db, other.id, manual.id, Status::Doing).unwrap();
        let third = store::test_create_project(&db, "Independent worker".into()).unwrap();
        let healthy = store::create_in(&db, third.id, input("Healthy slow worker")).unwrap();
        let old = store::claim_task(&db, false).unwrap().unwrap().execution_attempt.unwrap();
        store::set_playback_intent(&db, task.project_id, true).unwrap();
        let hold = Uuid::new_v4();
        crate::maintenance::set(&db, hold, true).unwrap();
        let (quota, receiver) = watch::channel(crate::usage::UsageStatus {
            paused: true, ..Default::default()
        });
        let (executor, mut attempts) = observed_executor();
        let queues = ProjectQueues::new(db.clone(), executor.clone(), UsageGuard::from_receiver(receiver));
        let runner = queues.for_project(task.project_id).unwrap();
        wait_queue(&runner, |state| state.error.as_deref().is_some_and(|error|
            error.contains("Injected unavailable"))).await;
        assert!(runner.state().await.playing);
        assert_eq!(store::get(&db, task.id).unwrap().execution_state, ExecutionState::Running);
        assert!(store::goal_attempts_in(&db, task.project_id, task.id).unwrap().is_empty());
        assert!(store::expected_workers(&db, other.id).unwrap().is_empty());
        assert!(attempts.try_recv().is_err());

        // The first disconnected observation caused no mutation. Drop the
        // reconnect wake; advance only the production five-minute timer.
        executor.worker_observations.lock().unwrap()
            .insert((task.project_id, task.id, old), WorkerObservation::Gone { before_dispatch: true });
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(300)).await;
        wait_queue(&runner, |state| state.error.is_none()).await;
        let history = store::goal_attempts_in(&db, task.project_id, task.id).unwrap();
        assert_eq!(history[0].attempt_id, old);
        assert_eq!(history[0].disposition, "diagnostic_scheduled");
        assert!(!history[0].execution_succeeded);
        assert!(history[0].report.is_none());
        assert_eq!(history[0].checkpoint, Some(crate::types::EffectClass::PreSend));
        assert!(attempts.try_recv().is_err());
        queues.release_maintenance(hold).await.unwrap();
        assert!(attempts.try_recv().is_err());
        quota.send_modify(|status| status.paused = false);
        let (id, release) = next_attempt(&mut attempts).await;
        assert_eq!(id, task.id);
        let resumed = store::expected_workers(&db, task.project_id).unwrap().pop().unwrap().attempt;
        assert_ne!(resumed, old);
        assert!(!store::record_worker_result(&db, task.project_id, task.id, old,
            &ExecutionResult::verified_fixture("late first result")).unwrap());

        let peer = queues.for_project(third.id).unwrap();
        peer.set_playing(true).await.unwrap();
        let (id, healthy_release) = next_attempt(&mut attempts).await;
        assert_eq!(id, healthy.id);
        let peer_attempt = store::expected_workers(&db, third.id).unwrap().pop().unwrap().attempt;
        // Even a scoped false negative cannot overrule an owned local future.
        executor.worker_observations.lock().unwrap().insert(
            (third.id, healthy.id, peer_attempt), WorkerObservation::Gone { before_dispatch: true });
        queues.wake_workspace_reconciliation(third.id);
        tokio::time::advance(Duration::from_secs(300)).await;
        assert!(store::goal_attempts_in(&db, third.id, healthy.id).unwrap().is_empty());
        assert_eq!(store::expected_workers(&db, third.id).unwrap()[0].attempt, peer_attempt);
        assert_eq!(store::get_in(&db, other.id, manual.id).unwrap().execution_state, ExecutionState::Idle);
        assert!(attempts.try_recv().is_err());
        release.send(()).unwrap();
        let (id, next_release) = next_attempt(&mut attempts).await;
        assert_eq!(id, next.id);
        assert_eq!(store::get(&db, later.id).unwrap().status, Status::Todo);
        assert!(attempts.try_recv().is_err());
        healthy_release.send(()).unwrap();
        wait_queue(&peer, |state| state.active_task_ids.is_empty()).await;
        assert_eq!(store::get_in(&db, third.id, healthy.id).unwrap().execution_state, ExecutionState::Succeeded);
        drop(next_release);
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn expected_worker_recovers_finished_first_and_cancel_fences_late_result() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("finish-race.sqlite");
        store::test_initialize(&db).unwrap();
        let task = store::create(&db, input("Verified before crash")).unwrap();
        let next = store::create(&db, input("Successor")).unwrap();
        let other = store::test_create_project(&db, "Cancelled project".into()).unwrap();
        let cancelled = store::create_in(&db, other.id, input("Cancelled with late receipt")).unwrap();
        let held = store::create_in(&db, other.id, input("Not admitted after cancel")).unwrap();
        let claim = store::claim_task(&db, false).unwrap().unwrap();
        let lost = store::claim_task_in(&db, other.id, false).unwrap().unwrap();
        let attempt = claim.execution_attempt.unwrap();
        let cancelled_attempt = lost.execution_attempt.unwrap();
        let result = ExecutionResult::verified_fixture("completion survived restart");
        assert!(store::record_worker_result(&db, task.project_id, task.id, attempt, &result).unwrap());
        assert!(!store::record_worker_result(&db, task.project_id, task.id, attempt,
            &ExecutionResult::verified_fixture("conflicting completed evidence")).unwrap());
        store::request_worker_cancel(&db, &lost, cancelled_attempt).unwrap();
        assert!(!store::record_worker_result(&db, other.id, cancelled.id, cancelled_attempt, &result).unwrap());
        for id in [task.project_id, other.id] {
            store::set_playback_intent(&db, id, true).unwrap();
        }
        let (executor, mut attempts) = observed_executor();
        executor.worker_observations.lock().unwrap().insert(
            (other.id, cancelled.id, cancelled_attempt), WorkerObservation::Finished(result));
        let queues = ProjectQueues::new(db.clone(), executor, UsageGuard::disabled());
        let cancelled_runner = queues.for_project(other.id).unwrap();
        let (id, release) = next_attempt(&mut attempts).await;
        assert_eq!(id, next.id);
        wait_queue(&cancelled_runner, |state| !state.playing && state.error.is_some()).await;
        assert_eq!(store::get(&db, task.id).unwrap().execution_output.as_deref(), Some("completion survived restart"));
        assert_eq!(store::goal_attempts_in(&db, task.project_id, task.id).unwrap()[0].disposition, "achieved");
        let history = store::goal_attempts_in(&db, other.id, cancelled.id).unwrap();
        assert_eq!(history[0].disposition, "waiting");
        assert!(!history[0].execution_succeeded);
        assert!(!store::playback_intent(&db, other.id).unwrap());
        assert_eq!(store::get_in(&db, other.id, held.id).unwrap().status, Status::Todo);
        assert!(attempts.try_recv().is_err());
        release.send(()).unwrap();
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn expected_worker_escalates_once_and_late_proof_respects_explicit_pause() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("retained-cleanup.sqlite");
        store::test_initialize(&db).unwrap();
        let task = store::create(&db, input("Retained cleanup")).unwrap();
        let mut successor = input("Requires verified terminal success");
        successor.prerequisite_ids = vec![task.id];
        let next = store::create(&db, successor).unwrap();
        let attempt = store::claim_task(&db, false).unwrap().unwrap().execution_attempt.unwrap();
        let runtime = Uuid::new_v4();
        store::set_playback_intent(&db, task.project_id, true).unwrap();
        // Inject the first observation's age, not its disposition.
        let first = now_ms() - store::WORKER_RECOVERY_DEADLINE_MS;
        store::record_worker_incident(&db, &task, attempt, store::WorkerIssue::CleanupIncomplete,
            "Guarded close response lost", Some((runtime, "closing_pane")), first).unwrap();
        let (executor, mut admissions) = observed_executor();
        let key = (task.project_id, task.id, attempt);
        executor.worker_observations.lock().unwrap().insert(key, WorkerObservation::Cleanup {
            runtime, phase: "closing_pane", reason: "Root gone; live enrolled shell".into(),
        });
        let queues = ProjectQueues::new(db.clone(), executor.clone(), UsageGuard::disabled());
        let queue = queues.for_project(task.project_id).unwrap();
        wait_queue(&queue, |state| state.error.as_deref().is_some_and(|e| e.contains("Needs attention"))).await;
        assert!(queue.state().await.playing);
        let readback = rusqlite::Connection::open(&db).unwrap();
        let audit = || readback.query_row(
            "SELECT first_failure,escalated_ms,resolved_ms,cleanup_phase,disposition FROM task_worker_incidents WHERE attempt_id=?1",
            [attempt.to_string()], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u64>(1)?,
                 r.get::<_, Option<u64>>(2)?, r.get::<_, String>(3)?, r.get::<_, Option<String>>(4)?)),
        ).unwrap();
        let initial = audit();
        assert_eq!(initial.0, "Guarded close response lost");
        assert_eq!(initial.3, "closing_pane");
        assert!(initial.2.is_none());
        // The shell-alone field incident is not a stranded managed turn.
        // Tick twice with identical evidence, then disconnect and reconnect.
        tokio::time::pause();
        for _ in 0..2 {
            let before = executor.worker_reads.load(Ordering::Relaxed);
            tokio::time::advance(Duration::from_secs(300)).await;
            tokio::time::timeout(Duration::from_secs(2), async {
                while executor.worker_reads.load(Ordering::Relaxed) == before {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }).await.unwrap();
            assert_eq!(audit(), initial);
            assert_eq!(executor.cancellations.load(Ordering::Relaxed), 0);
            assert_eq!(executor.closes.load(Ordering::Relaxed), 0);
            assert!(admissions.try_recv().is_err());
        }
        executor.worker_observations.lock().unwrap().insert(key,
            WorkerObservation::Unknown("Original native transport disconnected".into()));
        queues.wake_workspace_reconciliation(task.project_id);
        wait_queue(&queue, |state| state.error.as_deref().is_some_and(|e| e.contains("transport disconnected"))).await;
        assert_eq!(initial, audit(), "a new observation is not a new alert or deadline");
        executor.worker_observations.lock().unwrap().insert(key, WorkerObservation::Cleanup {
            runtime, phase: "closing_pane", reason: "Root gone; live enrolled shell".into(),
        });
        queues.wake_workspace_reconciliation(task.project_id);
        wait_queue(&queue, |state| state.error.as_deref().is_some_and(|e| e.contains("live enrolled shell"))).await;
        assert_eq!(audit(), initial);
        assert_eq!(executor.closes.load(Ordering::Relaxed), 0);
        assert!(admissions.try_recv().is_err());
        assert_eq!(store::get(&db, next.id).unwrap().blocked_by, [task.id]);
        let retained = store::get(&db, task.id).unwrap();
        assert_eq!(retained.execution_state, ExecutionState::Running);
        assert!(retained.execution_error.unwrap().contains("closing_pane"));
        queue.set_playing(false).await.unwrap();
        executor.worker_observations.lock().unwrap().insert(key,
            WorkerObservation::Finished(ExecutionResult::verified_fixture("verified cleanup and terminal receipt")));
        queues.wake_workspace_reconciliation(task.project_id);
        wait_queue(&queue, |state| state.error.is_none()).await;
        assert_eq!(store::get(&db, task.id).unwrap().execution_state, ExecutionState::Succeeded);
        assert_eq!(audit().4.as_deref(), Some("achieved"));
        assert_eq!(audit().1, initial.1);
        assert!(audit().2.is_some());
        assert!(admissions.try_recv().is_err());
        assert!(!store::playback_intent(&db, task.project_id).unwrap());
        queue.set_playing(true).await.unwrap();
        let (id, release) = next_attempt(&mut admissions).await;
        assert_eq!(id, next.id);
        assert!(admissions.try_recv().is_err());
        release.send(()).unwrap();
        queues.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn startup_and_claim_refusals_keep_the_actor_and_latest_intent() {
        for pause in [false, true] {
            let dir = tempdir().unwrap();
            let db = dir.path().join("authority.sqlite");
            store::test_initialize(&db).unwrap();
            let task = store::create(&db, input("One durable admission")).unwrap();
            store::set_playback_intent(&db, task.project_id, true).unwrap();
            let sql = rusqlite::Connection::open(&db).unwrap();
            sql.execute_batch("ALTER TABLE connection_generations RENAME TO unavailable_generations;
                CREATE TRIGGER refuse_claim BEFORE INSERT ON connection_task_attempts
                BEGIN SELECT RAISE(ABORT,'fixture claim refusal'); END;").unwrap();
            let (executor, mut attempts) = observed_executor();
            let runner = QueueRunner::new_in(db.clone(), executor, task.project_id, UsageGuard::disabled());
            wait_queue(&runner, |s| s.error.as_deref().is_some_and(|e| e.contains("Startup admission held"))).await;
            assert!(attempts.try_recv().is_err());
            if pause { runner.set_playing(false).await.unwrap(); }
            sql.execute_batch("ALTER TABLE unavailable_generations RENAME TO connection_generations;").unwrap();
            runner.wake.notify_one();
            if pause {
                wait_queue(&runner, |s| !s.playing && s.error.is_none()).await;
                assert!(attempts.try_recv().is_err());
                runner.set_playing(true).await.unwrap();
            }
            wait_queue(&runner, |s| s.playing && s.error.as_deref().is_some_and(|e| e.contains("fixture claim refusal"))).await;
            assert!(store::playback_intent(&db, task.project_id).unwrap());
            assert!(store::expected_workers(&db, task.project_id).unwrap().is_empty());
            assert!(attempts.try_recv().is_err());
            sql.execute_batch("DROP TRIGGER refuse_claim;").unwrap();
            runner.wake.notify_one();
            let (id, release) = next_attempt(&mut attempts).await;
            assert_eq!(id, task.id);
            release.send(()).unwrap();
            wait_queue(&runner, |s| s.active_task_ids.is_empty() && s.error.is_none()).await;
            assert_eq!(store::goal_attempts_in(&db, task.project_id, id).unwrap()[0].disposition, "achieved");
            assert!(attempts.try_recv().is_err());
            runner.shutdown().await.unwrap();
        }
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
    async fn resource_pressure_blocks_claims_without_changing_play_or_capacity() {
        use crate::resources::Pressure;
        let directory = tempdir().unwrap();
        let database = directory.path().join("resources.sqlite3");
        store::test_initialize(&database).unwrap();
        let first = independent_task(&database, "First", "a");
        let peer = independent_task(&database, "Peer", "b");
        let (executor, mut attempts) = observed_executor();
        let usage = UsageGuard::disabled();
        let gate = usage.resources.clone();
        gate.sample(Pressure::Critical);
        let runner = QueueRunner::new(database.clone(), executor, usage);
        runner.set_playing(true).await.unwrap();
        let limit = runner.control_parallelism(ProjectParallelism { max_parallel_tasks: 2 }).await.unwrap();
        assert_eq!(limit.max_parallel_tasks, 2);
        assert!(runner.state().await.playing);
        assert_eq!(store::get(&database, first.id).unwrap().execution_state, ExecutionState::Idle);
        for _ in 0..10 { gate.sample(Pressure::Healthy); }
        let (a, finish_a) = next_attempt(&mut attempts).await;
        let (b, finish_b) = next_attempt(&mut attempts).await;
        assert_eq!(HashSet::from([a,b]), HashSet::from([first.id,peer.id]));
        gate.sample(Pressure::High);
        runner.set_playing(false).await.unwrap();
        for _ in 0..10 { gate.sample(Pressure::Healthy); }
        finish_a.send(()).unwrap();
        finish_b.send(()).unwrap();
        wait_queue(&runner, |s| s.active_task_ids.is_empty()).await;
        assert!(!runner.state().await.playing);
        runner.shutdown().await.unwrap();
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
    async fn backend_exit_drains_actors_without_acknowledging_project_deletion() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("exit-not-delete.sqlite3");
        store::test_initialize(&database).unwrap();
        let (executor, _) = observed_executor();
        let queues = ProjectQueues::new(database, executor.clone(), UsageGuard::disabled());
        let (send, scope_cleanup) = oneshot::channel();
        *executor.cleanup.lock().await = Some(scope_cleanup);
        send.send(Err("explicit project close was invoked".into())).unwrap();
        queues.shutdown().await.unwrap();
        assert_eq!(executor.closes.load(Ordering::SeqCst), 1);
        assert!(executor.cleanup.lock().await.is_some());
        assert!(queues.remove_project(crate::types::DEFAULT_PROJECT_ID).await.is_err());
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
        assert!(reopened.state().await.active_task_ids.is_empty());
        for id in [first.id, peer.id] {
            assert_eq!(store::goal_attempts_in(&database, first.project_id, id).unwrap()[0].disposition, "waiting");
            reopened.set_status(id, Status::Doing).await.unwrap();
        }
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
                concat!(
                    "# trackr-returns: [true,false]\nimport os,time\n",
                    "def choose(context):\n",
                    "    with open({0:?}, 'w') as ready:\n        ready.write(os.getcwd())\n",
                    "    os.replace({0:?}, {1:?})\n",
                    "    while True:\n        time.sleep(0.01)\n",
                ),
                started.with_extension("tmp").to_string_lossy(),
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
    async fn startup_recovery_refuses_play_until_both_ledgers_are_readable() {
        for table in ["connection_generations", "connection_decisions"] {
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
            wait_queue(&queue, |s| s.error.as_deref().is_some_and(|e| e.contains("Startup admission held"))).await;
            let diagnostic = queue.state().await.error.unwrap();
            assert_eq!(
                queue.set_playing(true).await.unwrap_err().to_string(),
                diagnostic
            );
            db.execute_batch(&format!(
                "ALTER TABLE unavailable_history RENAME TO {table}"
            ))
            .unwrap();
            queues.reconcile_project(id).unwrap();
            wait_queue(&queue, |s| !s.playing && s.error.is_none()).await;
            assert!(!store::playback_intent(&database, id).unwrap());
            queues.shutdown().await.unwrap();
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
            Err(QueueError::Execution(ExecutionError::Conflict(_)))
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
    async fn doing_preempts_but_never_replays_interrupted_goal_automatically() {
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
        assert_eq!(interrupted.execution_state, ExecutionState::Failed);
        assert!(interrupted.execution_error.as_deref().unwrap().contains("interrupted"));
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
                    lane_move: None,
                })
                .await,
            Err(QueueError::Store(store::StoreError::OrderingConflict))
        ));
        for expected in [selected.id, earlier.id, remaining.id] {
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
        let mut retained = store::get(&database, previous.id).unwrap();
        assert!(retained.execution_error.take().unwrap().contains("owned descendant still alive"));
        assert_eq!(retained, before.tasks[0]);
        assert_eq!(store::get(&database, selected.id).unwrap(), before.tasks[1]);
        assert!(store::playback_intent(&database, previous.project_id).unwrap());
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
        assert_eq!(todo.execution_state, ExecutionState::Failed);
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
        let mut retained = store::get(&database, unowned.id).unwrap();
        assert!(retained.execution_error.take().unwrap().contains("Injected unavailable worker source"));
        assert_eq!(retained, before.tasks[0]);
        assert_eq!(store::get(&database, selected.id).unwrap(), before.tasks[1]);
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
                lane_move: None,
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
        fn ready(&self, _: Uuid) -> CloseFuture {
            Box::pin(async { Ok(()) })
        }
        fn execute(&self, task: Task, _cancellation: Cancellation) -> ExecutionFuture {
            let fail = self.first.swap(false, std::sync::atomic::Ordering::SeqCst);
            self.attempted.send(task.id).unwrap();
            Box::pin(async move {
                if fail {
                    ExecutionResult::failure("model failure")
                } else {
                    ExecutionResult::verified_fixture("done")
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
        fn ready(&self, _: Uuid) -> CloseFuture {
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
            fn ready(&self, _: Uuid) -> CloseFuture {
                Box::pin(async { Ok(()) })
            }
            fn execute(&self, task: Task, mut cancellation: Cancellation) -> ExecutionFuture {
                let (release, released) = oneshot::channel();
                self.0.send((task.id, release)).unwrap();
                Box::pin(async move {
                    tokio::select! {
                        _ = released => ExecutionResult::verified_fixture(task.id.to_string()),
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
            self.ready(_agent.project_id)
        }
        fn ready(&self, _: Uuid) -> CloseFuture {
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

    #[tokio::test]
    async fn bare_native_success_never_completes_an_ordinary_goal() {
        let dir = tempdir().unwrap();
        let database = dir.path().join("missing.sqlite");
        store::test_initialize(&database).unwrap();
        let task = store::create(&database, input("Goal")).unwrap();
        let mut dependent = input("Requires success");
        dependent.prerequisite_ids.push(task.id);
        let dependent = store::create(&database, dependent).unwrap();
        let independent = independent_task(&database, "Independent work", "independent");
        let (started, mut attempts) = mpsc::unbounded_channel();
        let runner = QueueRunner::new(database.clone(), Arc::new(OutcomeExecutor(started)), UsageGuard::disabled());
        runner.set_playing(true).await.unwrap();
        let (first, finish) = tokio::time::timeout(Duration::from_secs(2), attempts.recv()).await.unwrap().unwrap();
        assert_eq!(first, task.id);
        finish.send(ExecutionResult::success("Everything succeeded, says the transcript.")).unwrap();
        let (next, finish) = tokio::time::timeout(Duration::from_secs(2), attempts.recv()).await.unwrap().unwrap();
        assert_eq!(next, independent.id);
        finish.send(ExecutionResult::verified_fixture("Independent work complete")).unwrap();
        wait_queue(&runner, |state| state.playing && state.active_task_ids.is_empty()).await;
        let history = store::goal_attempts_in(&database, task.project_id, task.id).unwrap();
        assert_eq!(history.len(), 1);
        assert!(history[0].execution_succeeded);
        assert!(history[0].report.is_none());
        assert_eq!(history[0].disposition, "waiting");
        assert_eq!(store::get(&database, task.id).unwrap().execution_state, ExecutionState::Failed);
        assert_eq!(store::get(&database, dependent.id).unwrap().blocked_by, [task.id]);
        assert!(attempts.try_recv().is_err());
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn repeated_safe_partial_gets_one_changed_approach_then_holds_without_disarming_play() {
        let dir = tempdir().unwrap();
        let database = dir.path().join("partial.sqlite");
        store::test_initialize(&database).unwrap();
        let task = store::create(&database, input("Goal")).unwrap();
        let (started, mut attempts) = mpsc::unbounded_channel();
        let runner = QueueRunner::new(database.clone(), Arc::new(OutcomeExecutor(started)), UsageGuard::disabled());
        runner.set_playing(true).await.unwrap();
        for _ in 0..3 {
            let (id, finish) = tokio::time::timeout(Duration::from_secs(2), attempts.recv()).await.unwrap().unwrap();
            assert_eq!(id, task.id);
            finish.send(ExecutionResult {
                goal_report: Some(GoalReport { outcome: crate::types::GoalOutcome::Partial,
                    reason: "One check still fails".into(), evidence: "Observed result 2 of 3".into(), replay_safe: true }),
                ..ExecutionResult::success("native exit zero")
            }).unwrap();
        }
        wait_queue(&runner, |s| s.playing && s.active_task_ids.is_empty()).await;
        assert!(runner.state().await.error.as_deref().unwrap().contains("escalated"));
        runner.set_playing(true).await.unwrap();
        assert!(runner.state().await.active_task_ids.is_empty() && attempts.try_recv().is_err());
        let history = store::goal_attempts_in(&database, task.project_id, task.id).unwrap();
        assert_eq!(history.iter().map(|a| a.disposition.as_str()).collect::<Vec<_>>(),
            ["retry_scheduled", "repair_scheduled", "escalated"]);
        assert!(history.iter().all(|a| a.execution_succeeded));
        runner.shutdown().await.unwrap();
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
            ExecutionResult::verified_fixture("original source output").with_subtasks(vec!["original subtask".into()])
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
        releases.remove(&peer.id).unwrap().send(ExecutionResult::verified_fixture("peer output")).unwrap();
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
        releases.remove(&hard.id).unwrap().send(ExecutionResult::verified_fixture("peer original")).unwrap();
        wait_queue(&runner, |state| state.error.as_ref().is_some_and(|error| error.contains("peer write refused"))).await;

        let (unlock, writer) = engine_lane_writer(&database).await;
        releases.remove(&transient.id).unwrap().send(ExecutionResult::verified_fixture("first result")).unwrap();
        let mut observed = runner.state.clone();
        tokio::time::timeout(Duration::from_secs(14), observed.wait_for(|state| {
            state.error.as_ref().is_some_and(|error| error.contains("2 pending") && error.contains("peer write refused"))
        })).await.unwrap().unwrap();
        unlock.send(()).unwrap();
        writer.join().unwrap();
        wait_queue(&runner, |state| state.active_task_ids == [hard.id]).await;

        let state = runner.state().await;
        assert!(state.playing, "the pending receipt holds admission, not Play intent");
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
    async fn engine_lane_nonbusy_completion_waits_for_reconciliation_without_redispatch() {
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
        original.send(ExecutionResult::verified_fixture("result kept in memory")).unwrap();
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
        runner.wake.notify_one();
        wait_queue(&runner, |state| state.active_task_ids.is_empty()).await;
        assert_eq!(store::get(&database, task.id).unwrap().execution_output.as_deref(), Some("result kept in memory"));
        assert!(attempts.try_recv().is_err());
        runner.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn rejected_routing_commit_recovers_without_another_evaluation_or_play() {
        for pause in [false, true] {
            let dir = tempdir().unwrap();
            let db = dir.path().join("routing-commit.sqlite");
            store::test_initialize(&db).unwrap();
            let source = store::create(&db, input("Source")).unwrap();
            let target = store::create(&db, input("Destination")).unwrap();
            let edge = judge_route(&db, source.id, target.id);
            let (send, mut starts) = mpsc::unbounded_channel();
            let queue = QueueRunner::new(db.clone(), Arc::new(OutcomeExecutor(send)), UsageGuard::disabled());
            queue.set_playing(true).await.unwrap();
            let (id, finish) = starts.recv().await.unwrap();
            assert_eq!(id, source.id);
            finish.send(ExecutionResult::verified_fixture("source finished")).unwrap();
            let (decision, vote) = starts.recv().await.unwrap();
            let sql = rusqlite::Connection::open(&db).unwrap();
            sql.execute_batch("CREATE TRIGGER offline BEFORE INSERT ON connection_task_admissions
                BEGIN SELECT RAISE(ABORT,'grant store unavailable'); END").unwrap();
            vote.send(ExecutionResult::success(serde_json::json!({
                "choice": edge.configuration.options[0].id
            }).to_string())).unwrap();
            wait_queue(&queue, |s| s.error.as_deref().is_some_and(|e| e.contains("grant store unavailable"))).await;
            assert!(queue.state().await.playing);
            assert_eq!(routing::decision(&db, decision).unwrap().status, "evaluating");
            assert_eq!(routing::get(&db, edge.id).unwrap().traversals, 0);
            if pause { queue.set_playing(false).await.unwrap(); }
            sql.execute_batch("DROP TRIGGER offline").unwrap();
            queue.wake.notify_one();
            wait_queue(&queue, |_| routing::decision(&db, decision).unwrap().status == "resolved").await;
            assert_eq!(routing::get(&db, edge.id).unwrap().traversals, 1);
            assert_eq!(store::playback_intent(&db, source.project_id).unwrap(), !pause);
            if !pause {
                let (id, finish) = tokio::time::timeout(Duration::from_secs(2), starts.recv()).await.unwrap().unwrap();
                assert_eq!(id, target.id);
                finish.send(ExecutionResult::verified_fixture("destination finished")).unwrap();
                wait_queue(&queue, |s| s.active_task_ids.is_empty()).await;
            } else {
                assert_eq!(store::get(&db, target.id).unwrap().execution_state, ExecutionState::Idle);
            }
            assert!(starts.try_recv().is_err());
            queue.shutdown().await.unwrap();
        }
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
                .send(ExecutionResult::verified_fixture("peer completed"))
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
            .send(ExecutionResult::verified_fixture("source completed"))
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
            .send(ExecutionResult::verified_fixture("earlier completed"))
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
            .send(ExecutionResult::verified_fixture("unrelated lane completed"))
            .unwrap();
        complete.send(ExecutionResult {
            goal_report: Some(GoalReport { outcome: crate::types::GoalOutcome::Partial,
                reason: "One target check remains".into(), evidence: "First target check passed".into(), replay_safe: true }),
            ..ExecutionResult::success("target process completed")
        }).unwrap();
        let (retry_id, complete) = tokio::time::timeout(Duration::from_secs(2), attempts.recv())
            .await.unwrap().unwrap();
        assert_eq!(retry_id, target.id, "Only the same selected branch may spend the scoped retry");
        complete
            .send(ExecutionResult::verified_fixture("target completed"))
            .unwrap();
        wait_queue(&runner, |state| state.active_task_ids.is_empty()).await;
        let goals = store::goal_attempts_in(&database, target.project_id, target.id).unwrap();
        assert_eq!(goals.iter().map(|row| row.disposition.as_str()).collect::<Vec<_>>(), ["retry_scheduled", "achieved"]);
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
        fn ready(&self, _: Uuid) -> CloseFuture {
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
                iteration_elapsed_ms: Some(20),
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
                finish.send(ExecutionResult::verified_fixture("done")).unwrap();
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
    async fn afk_explicit_start_deletion_skips_interrupted_goal() {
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
        let held = store::get(&database, previous.id).unwrap();
        assert_eq!(held.status, Status::Todo);
        assert_eq!(held.execution_state, ExecutionState::Failed);
        assert_eq!(queue.state().await.active_task_ids, vec![earlier.id]);
        assert_eq!(
            executor
                .cancellations
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        for expected in [earlier.id, remaining.id] {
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
        assert_eq!(interrupted.execution_state, ExecutionState::Failed);
        assert_eq!(interrupted.execution_output.as_deref(), Some("racing completion"));
        assert!(interrupted.execution_error.as_deref().unwrap().contains("interrupted"));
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
        pause: std::sync::Mutex<std::collections::HashMap<Uuid, watch::Sender<bool>>>,
        provision_gate: Arc<Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>>,
    }

    impl MaintenanceExecutor {
        fn pause_gate(&self, project: Uuid) -> watch::Sender<bool> {
            self.pause.lock().unwrap().entry(project).or_insert_with(|| watch::channel(false).0).clone()
        }
    }

    impl TaskExecutor for MaintenanceExecutor {
        fn ready(&self, _: Uuid) -> CloseFuture {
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
            let mut pause = self.pause_gate(task.project_id).subscribe();
            let attempts = self.attempts.clone();
            Box::pin(async move {
                let (finish, completed) = oneshot::channel();
                // Report only once this actual executor future has begun.
                attempts.send((task.id, finish)).unwrap();
                tokio::select! {
                    _ = async {
                        completed.await.unwrap();
                        pause.wait_for(|paused| !paused).await.unwrap();
                    } => ExecutionResult::verified_fixture("completed without interruption"),
                    _ = cancellation.cancelled() => ExecutionResult::failure("unexpected cancellation"),
                }
            })
        }
        fn set_dispatch_paused(&self, project: Uuid, paused: bool) {
            self.pause_gate(project).send_replace(paused);
        }
        fn dispatch_paused(&self, project: Uuid) -> bool {
            *self.pause_gate(project).borrow()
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
                pause: Default::default(),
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
        assert!(queue.state().await.playing);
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
        queue.connections().await.unwrap();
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
    async fn maintenance_rejects_explicit_task_list_and_generation_admissions() {
        let directory = tempdir().unwrap();
        let database = directory.path().join("maintenance-admissions.sqlite3");
        store::test_initialize(&database).unwrap();
        let source = store::create(&database, input("Source")).unwrap();
        let target = store::create(&database, input("Target")).unwrap();
        let connection = judge_route(&database, source.id, target.id);
        let (executor, mut attempts) = observed_executor();
        let queues = ProjectQueues::new(database.clone(), executor, UsageGuard::disabled());
        let queue = queues.for_project(source.project_id).unwrap();
        let owner = Uuid::new_v4();
        queues.acquire_maintenance(owner).await.unwrap();

        assert!(matches!(
            queue.generate_connection(connection.configuration).await,
            Err(QueueError::Maintenance(MaintenanceError::Conflict(_)))
        ));
        assert!(matches!(
            queue.generate_list(
                serde_json::from_value(serde_json::json!({"goals":"New work","expected_goals_revision":0,"model":"provider/model"})).unwrap(),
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
            complete.send(ExecutionResult::verified_fixture("done")).unwrap();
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
            .send(ExecutionResult::verified_fixture("source finished"))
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
            .send(ExecutionResult::verified_fixture("target finished"))
            .unwrap();
        wait_queue(&queue, |state| state.active_task_ids.is_empty()).await;
        queues.shutdown().await.unwrap();
    }
}
