use reqwest::blocking::Client;
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    io::{self, BufRead, BufReader, Write},
    net::TcpListener,
    os::unix::{fs::PermissionsExt, net::UnixListener},
    path::Path,
    process::{Child, Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt},
    sync::oneshot,
    task::JoinSet,
};
use uuid::Uuid;

/// These paused HTTP/MCP persistence tests inject the executor boundary explicitly.
/// NativeWorkspace is deliberately static: this harness does not claim to exercise
/// real OMP processes, native agent ownership, or workspace-deletion cleanup.
struct ContractExecutor {
    journal: std::path::PathBuf,
}

impl ContractExecutor {
    fn record(&self, operation: &str, task: &herdr_trackr::types::Task) -> Result<(), String> {
        let mut journal = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.journal)
            .map_err(|error| error.to_string())?;
        writeln!(
            journal,
            "{}",
            json!({
                "operation": operation, "task_id": task.id, "model": task.model,
                "task_kind": task.task_kind,
            })
        )
        .map_err(|error| error.to_string())
    }
}

impl herdr_trackr::queue::TaskExecutor for ContractExecutor {
    fn ready(&self, _: Uuid) -> herdr_trackr::queue::CloseFuture {
        Box::pin(async { Ok(()) })
    }
    fn provision(&self, task: herdr_trackr::types::Task) -> herdr_trackr::queue::CloseFuture {
        let result = if matches!(
            task.model.as_deref(),
            Some("provider/model" | "provider/supervisor")
        ) {
            self.record("provision", &task)
        } else {
            Err("Model is not in the deterministic contract fixture catalog".into())
        };
        Box::pin(async move { result })
    }
    fn release(&self, task: herdr_trackr::types::Task) -> herdr_trackr::queue::CloseFuture {
        let result = self.record("release", &task);
        Box::pin(async move { result })
    }
    fn execute(
        &self,
        _task: herdr_trackr::types::Task,
        _cancellation: herdr_trackr::queue::Cancellation,
    ) -> herdr_trackr::queue::ExecutionFuture {
        panic!("Paused transport contracts must not execute a prompt")
    }
    fn cancel(&self, _task: herdr_trackr::types::Task) -> herdr_trackr::queue::CloseFuture {
        panic!("Paused transport contracts must not cancel an active execution")
    }
    fn close(&self) -> herdr_trackr::queue::CloseFuture {
        Box::pin(async { Ok(()) })
    }
}

#[test]
#[ignore = "Child server entrypoint; requires the parent-owned fixture environment"]
fn runtime_contract_fixture_server() {
    let directory = std::path::PathBuf::from(
        std::env::var_os("TRACKR_CONTRACT_DIRECTORY").expect("Missing parent fixture directory"),
    );
    let address = std::env::var("TRACKR_CONTRACT_ADDRESS").expect("Missing parent fixture address");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async move {
        let database = directory.join("tasks.sqlite3");
        let saves = directory.join("saves");
        herdr_trackr::launcher::prepare_save_directory(&saves).unwrap();
        herdr_trackr::store::initialize(&database).unwrap();
        herdr_trackr::questions::recover(&database).unwrap();
        herdr_trackr::todos::recover(&database).unwrap();
        herdr_trackr::store::interrupt_all_running(&database, "Contract server restarted").unwrap();
        let listener = tokio::net::TcpListener::bind(&address).await.unwrap();
        let mut state = herdr_trackr::api::AppState::new(
            database.clone(),
            directory.clone(),
            saves,
            format!("http://{address}"),
            None,
        ).unwrap();
        // The startup watcher observes only the static native workspace. It never
        // dispatches work; replace the public queue before any HTTP request is served.
        state.queue = herdr_trackr::queue::ProjectQueues::new(
            database,
            Arc::new(ContractExecutor {
                journal: directory.join("executor.jsonl"),
            }),
            state.usage.gate(),
        );
        tokio::time::timeout(Duration::from_secs(120), async {
            axum::serve(listener, herdr_trackr::api::router(state)).await
        })
        .await
        .expect("Contract child exceeded its bounded lifetime")
        .unwrap();
    });
}

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct NativeWorkspace {
    path: OsString,
    status: String,
    durable_id: Uuid,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl NativeWorkspace {
    fn new(directory: &Path) -> Self {
        let socket = directory.join("herdr.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let durable_id = Uuid::new_v4();
        let workspace = json!({
            "workspace_id": "w1",
            "durable_id": durable_id,
            "identity_persisted": true,
            "label": "Workspace 1",
            "cwd": directory,
            "creation_operation_id": null
        });
        std::fs::write(
            directory.join("native-workspace.json"),
            serde_json::to_vec(&workspace).unwrap(),
        )
        .unwrap();
        let bin = directory.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let executable = bin.join("herdr");
        std::fs::write(
            &executable,
            r#"#!/bin/sh
if [ "$#" -eq 3 ] && [ "$1" = status ] && [ "$2" = server ] && [ "$3" = --json ]; then
    printf '%s\n' "$TRACKR_TEST_HERDR_STATUS"
else
    printf '%s\n' 'Unsupported runtime fixture Herdr invocation' >&2
    exit 1
fi
"#,
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        )))
        .unwrap();
        let (shutdown, mut stopped) = oneshot::channel();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .unwrap();
        let thread = thread::spawn(move || {
            runtime.block_on(async move {
                let listener = tokio::net::UnixListener::from_std(listener).unwrap();
                let workspace = Arc::new(workspace);
                let mut connections = JoinSet::new();
                loop {
                    tokio::select! {
                        _ = &mut stopped => break,
                        accepted = listener.accept() => {
                            let (stream, _) = accepted.unwrap();
                            let workspace = workspace.clone();
                            connections.spawn(async move {
                                if let Err(error) = Self::serve(stream, &workspace).await {
                                    assert!(
                                        matches!(error.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset),
                                        "native fixture connection failed: {error}"
                                    );
                                }
                            });
                        }
                        finished = connections.join_next(), if !connections.is_empty() => {
                            finished.unwrap().expect("native fixture connection panicked");
                        }
                    }
                }
                connections.abort_all();
                while let Some(result) = connections.join_next().await {
                    if let Err(error) = result {
                        assert!(error.is_cancelled(), "native fixture connection panicked: {error}");
                    }
                }
            });
        });
        Self {
            path,
            status: json!({"socket": socket}).to_string(),
            durable_id,
            shutdown: Some(shutdown),
            thread: Some(thread),
        }
    }

    async fn serve(stream: tokio::net::UnixStream, workspace: &Value) -> io::Result<()> {
        let mut stream = tokio::io::BufReader::new(stream);
        let mut line = String::new();
        if stream.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        let request: Value = serde_json::from_str(&line).map_err(io::Error::other)?;
        let result = match request["method"].as_str() {
            Some("workspace.list") => Ok(json!({
                "type": "workspace_list",
                "identity_version": 1,
                "workspaces": [workspace]
            })),
            Some("workspace.get")
                if request["params"]["workspace_id"] == workspace["workspace_id"] =>
            {
                Ok(json!({"type": "workspace_info", "workspace": workspace}))
            }
            Some("workspace.get") => Err(json!({
                "code": "not_found", "message": "Workspace not found"
            })),
            Some("events.subscribe") if request["params"]["subscriptions"].is_array() => {
                Ok(json!({"type": "subscription_started"}))
            }
            Some("events.subscribe") => Err(json!({
                "code": "invalid_params", "message": "Subscriptions must be an array"
            })),
            _ => Err(json!({
                "code": "method_not_found",
                "message": format!("Unsupported fixture method: {}", request["method"])
            })),
        };
        let subscribed = request["method"] == "events.subscribe" && result.is_ok();
        let response = match result {
            Ok(result) => json!({"id": request["id"], "result": result}),
            Err(error) => json!({"id": request["id"], "error": error}),
        };
        stream
            .get_mut()
            .write_all(format!("{response}\n").as_bytes())
            .await?;
        if subscribed {
            // A static workspace has no changes, but its acknowledged stream stays
            // live until the backend disconnects or fixture teardown cancels it.
            line.clear();
            assert_eq!(
                stream.read_line(&mut line).await?,
                0,
                "unexpected subscription input"
            );
        }
        Ok(())
    }
}

impl Drop for NativeWorkspace {
    fn drop(&mut self) {
        let _ = self.shutdown.take().unwrap().send(());
        let joined = self.thread.take().unwrap().join();
        if !thread::panicking() {
            joined.expect("native fixture thread panicked");
        }
    }
}

struct Backend {
    // Field order stops the backend, joins the native listener/connections, then
    // removes their shared files. Restart replaces only the backend process.
    process: Process,
    native: NativeWorkspace,
    directory: TempDir,
    url: String,
    address: String,
    executor_fixture: bool,
}
impl Backend {
    fn new() -> Self {
        Self::new_with_fixture(true)
    }
    fn new_with_fixture(executor_fixture: bool) -> Self {
        let address = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .to_string();
        let directory = tempfile::tempdir().unwrap();
        let native = NativeWorkspace::new(directory.path());
        let process = Self::spawn(&directory, &address, &native, executor_fixture);
        let mut backend = Self {
            process,
            native,
            directory,
            url: format!("http://{address}"),
            address,
            executor_fixture,
        };
        backend.ready();
        backend.project_id();
        Client::new()
            .put(format!("{}/api/usage/policy", backend.url))
            .json(&json!({"enabled":false,"five_hour_percent":95,"weekly_percent":95}))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap();
        backend
    }
    fn spawn(
        directory: &TempDir,
        address: &str,
        native: &NativeWorkspace,
        executor_fixture: bool,
    ) -> Process {
        let mut command = if executor_fixture {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--ignored",
                    "--exact",
                    "runtime_contract_fixture_server",
                    "--nocapture",
                ])
                .env("TRACKR_CONTRACT_DIRECTORY", directory.path())
                .env("TRACKR_CONTRACT_ADDRESS", address);
            command
        } else {
            let mut command = Command::new(env!("CARGO_BIN_EXE_herdr-trackr"));
            command.args([
                "--database",
                directory.path().join("tasks.sqlite3").to_str().unwrap(),
                "--listen",
                address,
            ]);
            command
        };
        for (name, _) in std::env::vars_os() {
            if name.to_str().is_some_and(|name| name.starts_with("HERDR_")) {
                command.env_remove(name);
            }
        }
        Process(
            command
                .current_dir(directory.path())
                .env("PATH", &native.path)
                .env("HERDR_ENV", "1")
                .env("TRACKR_TEST_HERDR_STATUS", &native.status)
                .env("TRACKR_OMP_BIN", "/bin/false")
                .env_remove("TRACKR_COMPLETION_CHECKS")
                .env_remove("TASK_TRACKER_PROJECT_ID")
                .env_remove("TASK_TRACKER_API_URL")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap(),
        )
    }
    fn ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let client = Client::builder()
            .timeout(Duration::from_millis(200))
            .build()
            .unwrap();
        loop {
            assert!(
                self.process.0.try_wait().unwrap().is_none(),
                "backend child exited before ready"
            );
            if client
                .get(format!("{}/api/tasks", self.url))
                .send()
                .is_ok_and(|reply| reply.status().is_success())
            {
                return;
            }
            assert!(Instant::now() < deadline, "backend did not become ready");
            thread::sleep(Duration::from_millis(20));
        }
    }
    fn project_id(&self) -> Uuid {
        let listing: Value = Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
            .get(format!("{}/api/projects", self.url))
            .send()
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .unwrap();
        let projects = listing["projects"].as_array().unwrap();
        assert_eq!(projects.len(), 1, "{listing}");
        assert_eq!(listing["selected_project_id"], projects[0]["id"]);
        assert_eq!(
            projects[0]["workspace_binding"]["durable_id"],
            json!(self.native.durable_id)
        );
        let id: Uuid = serde_json::from_value(projects[0]["id"].clone()).unwrap();
        assert!(!id.is_nil());
        id
    }
    fn executor_events(&self) -> Vec<Value> {
        std::fs::read_to_string(self.directory.path().join("executor.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
    fn restart(&mut self) {
        let project_id = self.project_id();
        self.process.0.kill().unwrap();
        self.process.0.wait().unwrap();
        self.process = Self::spawn(
            &self.directory,
            &self.address,
            &self.native,
            self.executor_fixture,
        );
        self.ready();
        assert_eq!(self.project_id(), project_id);
    }
}

#[test]
fn production_binary_starts_against_static_native_workspace() {
    let backend = Backend::new_with_fixture(false);
    assert!(!backend.project_id().is_nil());
    let snapshot: Value = Client::new()
        .get(format!("{}/api/tasks", backend.url))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert!(snapshot["tasks"].as_array().unwrap().is_empty());
}

// Human-only tasks let the production queue reach an approved connection evaluator
// through its real completion path without provisioning an external model.
fn start_linked_evaluator(backend: &Backend, client: &Client, source_code: &str) {
    let post = |path: &str, body: Value| -> Value {
        client.post(format!("{}/api/{path}", backend.url)).json(&body)
            .send().unwrap().error_for_status().unwrap().json().unwrap()
    };
    let source = post("tasks", json!({"title":"Complete the source","task_kind":"prompt_user_to_complete_task"}));
    let target = post("tasks", json!({"title":"Destination","task_kind":"prompt_user_to_complete_task","trigger_mode":"connection_only"}));
    let file = backend.directory.path().join("approved.py");
    std::fs::write(&file, source_code).unwrap();
    let mut configuration = connection_configuration(&source, &[&target]);
    configuration["kind"] = json!("linked_code");
    configuration["code"] = json!({
        "language":"python","entrypoint":"choose","file":{"path":file,"sha256":""},
        "returns":[0,1],"mappings":[{"value":0,"choice":"normal"},
            {"value":1,"choice":configuration["options"][0]["id"]}]
    });
    create_connection(client, backend, configuration);
    // Play arms the queue. Under load the resource governor may need ten
    // healthy samples before admitting the task. Observe; never replay Play.
    let mut queue = post("queue", json!({"playing":true}));
    let deadline = Instant::now() + Duration::from_secs(30);
    while queue["active_task_ids"].as_array().is_some_and(Vec::is_empty) {
        assert_eq!(queue["playing"], true, "{queue}");
        assert!(Instant::now() < deadline, "source wasn't admitted: {queue}");
        thread::sleep(Duration::from_millis(100));
        queue = client.get(format!("{}/api/queue", backend.url))
            .send().unwrap().error_for_status().unwrap().json().unwrap();
    }
    assert_eq!(queue["active_task_ids"], json!([source["id"]]));
    let pending: Value = client.get(format!("{}/api/questions", backend.url))
        .send().unwrap().error_for_status().unwrap().json().unwrap();
    let question = pending["questions"].as_array().unwrap().iter()
        .find(|question| question["source"]["task_id"] == source["id"]).unwrap();
    let answer = post(&format!("questions/{}/answer", question["id"].as_str().unwrap()),
        json!({"kind":"prompt_user_to_complete_task","outcome":"finished"}));
    assert_eq!(answer["status"], "answered");
}

fn sole_decision(backend: &Backend, client: &Client) -> Value {
    let mut listing: Value = client.get(format!("{}/api/connection-decisions", backend.url))
        .send().unwrap().error_for_status().unwrap().json().unwrap();
    let decisions = listing["decisions"].as_array_mut().unwrap();
    assert_eq!(decisions.len(), 1);
    decisions.pop().unwrap()
}

fn assert_interrupted_decision(backend: &Backend, client: &Client, original: &Value) {
    let decision = sole_decision(backend, client);
    assert_eq!(decision["status"], "interrupted");
    assert_eq!(decision["id"], original["id"]);
    assert!(original["source_attempt_id"].is_string());
    assert_eq!(decision["source_attempt_id"], original["source_attempt_id"]);
    assert!(decision["choice"].is_null());
    let resume = client.post(format!("{}/api/queue", backend.url))
        .json(&json!({"playing":true})).send().unwrap();
    assert_eq!(resume.status().as_u16(), 409);
}

#[test]
fn engine_lane_backend_death_drains_detached_connection_before_database_reopen() {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let mut backend = Backend::new_with_fixture(false);
    let client = Client::builder().timeout(Duration::from_secs(5)).build().unwrap();
    let marker = backend.directory.path().join("command-pids");
    start_linked_evaluator(&backend, &client, r#"# trackr-returns: [0,1]
import os, time
from pathlib import Path
def choose(context):
    guard = os.getppid()
    if os.fork() == 0:
        os.setsid()
        p = Path("command-pids")
        tmp = p.with_suffix(".tmp")
        tmp.write_text(f'{guard} {os.getppid()} {os.getpid()}')
        tmp.rename(p)
        time.sleep(15)
        os._exit(0)
    os.wait()
    return 0
"#);

    let deadline = Instant::now() + Duration::from_secs(5);
    let marker_text = loop {
        if let Ok(value) = std::fs::read_to_string(&marker) { break value; }
        assert!(Instant::now() < deadline, "detached evaluator did not start");
        thread::sleep(Duration::from_millis(10));
    };
    let decision = sole_decision(&backend, &client);
    assert_eq!(decision["status"], "evaluating");
    let processes = marker_text.split_whitespace().map(|pid| {
        let pid: i32 = pid.parse().unwrap();
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) as i32 };
        assert!(fd >= 0, "process {pid} exited early");
        (pid, unsafe { OwnedFd::from_raw_fd(fd) })
    }).collect::<Vec<_>>();
    assert_eq!(processes.len(), 3);
    let (pid, guard) = &processes[0];
    assert_ne!(*pid as u32, backend.process.0.id());
    assert_eq!(unsafe { libc::getsid(*pid) }, *pid);
    let signal = |fd: &OwnedFd, sig: libc::c_int| unsafe {
        libc::syscall(libc::SYS_pidfd_send_signal, fd.as_raw_fd(), sig,
            std::ptr::null::<libc::siginfo_t>(), 0)
    };
    let db = std::fs::File::open(backend.directory.path().join("tasks.sqlite3")).unwrap();
    let lock = || unsafe { libc::flock(db.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    let mut unrelated = Process(Command::new("/bin/sleep").arg("20").spawn().unwrap());
    assert_eq!(signal(guard, libc::SIGSTOP), 0);
    let killed = backend.process.0.kill().and_then(|()| backend.process.0.wait());
    let fenced = lock() == -1 && io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock;
    let resumed = signal(guard, libc::SIGCONT);
    killed.unwrap();
    assert_eq!(resumed, 0);
    let mut escaped = false;
    for (_, child) in &processes[1..] {
        let mut poll = libc::pollfd { fd:child.as_raw_fd(), events:libc::POLLIN, revents:0 };
        if unsafe { libc::poll(&mut poll, 1, 2000) } != 1 {
            escaped = true;
            signal(child, libc::SIGKILL);
            unsafe { libc::poll(&mut poll, 1, 2000) };
        }
    }
    assert!(fenced, "database lock escaped the stopped command guard");
    assert!(!escaped, "connection processes survived backend death");
    assert!(unrelated.0.try_wait().unwrap().is_none());
    let deadline = Instant::now() + Duration::from_secs(5);
    while lock() != 0 {
        assert!(Instant::now() < deadline, "command guard did not release ownership");
        thread::sleep(Duration::from_millis(10));
    }
    drop(db);
    backend.process = Backend::spawn(&backend.directory, &backend.address, &backend.native, false);
    backend.ready();
    assert_interrupted_decision(&backend, &client, &decision);
    assert_eq!(std::fs::read_to_string(marker).unwrap(), marker_text);
}

#[test]
fn routing_write_refusal_reopens_with_original_choice_without_repeating_effect() {
    let mut backend = Backend::new_with_fixture(false);
    let client = Client::builder().timeout(Duration::from_secs(5)).build().unwrap();
    let marker = backend.directory.path().join("exact-effect");
    let db = rusqlite::Connection::open(backend.directory.path().join("tasks.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fixture_refuses_terminal BEFORE UPDATE ON connection_decisions
         WHEN NEW.status='resolved'
         BEGIN SELECT RAISE(ABORT,'synthetic terminal write refusal'); END;"
    ).unwrap();
    start_linked_evaluator(&backend, &client, r#"# trackr-returns: [0,1]
def choose(context):
    with open('exact-effect', 'a') as marker:
        marker.write('once\n')
    return 1
"#);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let queue: Value = client.get(format!("{}/api/queue", backend.url))
            .send().unwrap().error_for_status().unwrap().json().unwrap();
        if queue["error"].as_str().is_some_and(|message| message.contains("synthetic terminal write refusal")) {
            assert_eq!(queue["playing"], true, "a write hold is not user Pause");
            break;
        }
        assert!(Instant::now() < deadline, "{queue}");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "once\n");
    let decision = sole_decision(&backend, &client);
    assert_eq!(decision["status"], "evaluating");
    assert!(decision["choice"].is_null());
    assert_eq!(unsafe { libc::kill(backend.process.0.id() as i32, libc::SIGTERM) }, 0);
    let deadline = Instant::now() + Duration::from_secs(30);
    let exit = loop {
        if let Some(exit) = backend.process.0.try_wait().unwrap() { break exit; }
        assert!(Instant::now() < deadline, "backend failed to acknowledge SIGTERM within bound");
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(exit.code(), Some(1), "hard failure must not report clean drain");
    db.execute_batch("DROP TRIGGER fixture_refuses_terminal").unwrap();
    drop(db);
    backend.process = Backend::spawn(&backend.directory, &backend.address, &backend.native, false);
    backend.ready();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let restored = sole_decision(&backend, &client);
        assert_eq!(restored["id"], decision["id"]);
        assert_eq!(restored["source_attempt_id"], decision["source_attempt_id"]);
        if restored["status"] == "resolved" {
            assert_eq!(restored["choice"], decision["context"]["options"][0]["id"]);
            let destination = &decision["context"]["options"][0]["target"]["task_id"];
            let q: Value = client.get(format!("{}/api/queue", backend.url)).send().unwrap()
                .error_for_status().unwrap().json().unwrap();
            if q["active_task_ids"] == json!([destination]) { break; }
        }
        assert!(Instant::now() < deadline, "original receipt did not advance: {restored}");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "once\n");
}

#[test]
fn occupied_listen_address_does_not_recover_database_state() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("tasks.sqlite3");
    herdr_trackr::store::initialize(&database).unwrap();
    {
        let connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .execute(
                "INSERT INTO tasks(id,title,status,execution_state,project_id)
             VALUES(?1,'Disposable interrupted task','doing','running',?2)",
                [Uuid::new_v4().to_string(), Uuid::nil().to_string()],
            )
            .unwrap();
    }
    std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o600)).unwrap();
    let before = std::fs::read(&database).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_herdr-trackr"))
        .arg("--database")
        .arg(&database)
        .arg("--listen")
        .arg(listener.local_addr().unwrap().to_string())
        .arg("--workdir")
        .arg(directory.path())
        .arg("--save-directory")
        .arg(directory.path().join("saves"))
        .env("HERDR_ENV", "1")
        .env("HERDR_SOCKET_PATH", directory.path().join("no-native.sock"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        std::fs::read(database).unwrap() == before,
        "Failed bind mutated persisted state"
    );
    assert!(!directory.path().join("tasks.sqlite3.lock").exists());
    assert!(!directory.path().join("saves").exists());
}

#[test]
fn migration_only_preserves_execution_without_listener_saves_or_native_runtime() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("backup.sqlite3");
    herdr_trackr::store::initialize(&database).unwrap();
    let connection = rusqlite::Connection::open(&database).unwrap();
    let task = Uuid::new_v4().to_string();
    connection
        .execute(
            "INSERT INTO tasks(id,title,status,execution_state,project_id)
         VALUES(?1,'Still running','doing','running',?2)",
            [&task, &Uuid::nil().to_string()],
        )
        .unwrap();
    drop(connection);
    std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o600)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let saves = directory.path().join("must-not-exist");
    let output = Command::new(env!("CARGO_BIN_EXE_herdr-trackr"))
        .arg("--migrate-database-only")
        .arg("--database")
        .arg(&database)
        .arg("--listen")
        .arg(listener.local_addr().unwrap().to_string())
        .arg("--workdir")
        .arg(directory.path().join("missing-workdir"))
        .arg("--save-directory")
        .arg(&saves)
        .env_clear()
        .env("PATH", "")
        .env("HERDR_SOCKET_PATH", directory.path().join("no-native.sock"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!saves.exists());
    let connection = rusqlite::Connection::open(&database).unwrap();
    let state: (String, String) = connection
        .query_row(
            "SELECT status,execution_state FROM tasks WHERE id=?1",
            [&task],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(state, ("doing".into(), "running".into()));
}

#[test]
fn migration_only_cannot_touch_a_live_owned_database() {
    use std::os::fd::AsRawFd;
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("backup.sqlite3");
    std::fs::write(&database, b"must not migrate").unwrap();
    std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o600)).unwrap();
    let owner = std::fs::File::open(&database).unwrap();
    assert_eq!(
        unsafe { libc::flock(owner.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let output = Command::new(env!("CARGO_BIN_EXE_herdr-trackr"))
        .arg("--migrate-database-only")
        .arg("--database")
        .arg(&database)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(std::fs::read(&database).unwrap(), b"must not migrate");
    assert!(!directory.path().join("backup.sqlite3.lock").exists());
}

#[test]
fn backend_only_rejects_management_commands_without_mutating_configuration() {
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("launch.json");
    let configuration = serde_json::to_vec(&json!({
        "backend": directory.path().join(".local/bin/herdr-trackr"),
        "dashboard": directory.path().join(".local/bin/herdr-trackr-tui"),
        "database": directory.path().join("tasks.sqlite3"),
        "workdir": directory.path(),
        "save_directory": directory.path().join("saves"),
        "listen": "127.0.0.1:18099",
        "herdr_session": null,
        "title": "Rejected management combination"
    }))
    .unwrap();
    std::fs::write(&config, &configuration).unwrap();
    for args in [
        vec!["--backend-only", "install"],
        vec!["extension", "disable", "--backend-only"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_herdr-trackr-launch"))
            .arg("--config")
            .arg(&config)
            .args(args)
            .env("HOME", directory.path())
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert_eq!(std::fs::read(&config).unwrap(), configuration);
        assert!(!directory.path().join(".local/bin").exists());
        assert!(!directory.path().join("launch.json.extension.json").exists());
    }
}

#[test]
fn backend_only_reuses_backend_without_desktop_and_requires_existing_herdr() {
    let backend = Backend::new();
    let directory = backend.directory.path();
    let bin = directory.join("launcher-bin");
    std::fs::create_dir(&bin).unwrap();
    for (name, script) in [
        (
            "herdr",
            r#"#!/bin/sh
case "$*" in
  "status server --json") printf '%s\n' "$TRACKR_TEST_HERDR_STATUS";;
  "api snapshot") printf '%s\n' '{"result":{"snapshot":{"workspaces":[],"tabs":[],"panes":[]}}}';;
  *) printf forbidden > "$HOME/forbidden-launch"; exit 99;;
esac
"#,
        ),
        (
            "systemctl",
            r#"#!/bin/sh
case "$*" in
  "--user show-environment") exit 0;;
  "--user list-units "*-backend.service) exit 0;;
  *) printf forbidden > "$HOME/forbidden-launch"; exit 99;;
esac
"#,
        ),
        (
            "systemd-run",
            "#!/bin/sh\nprintf forbidden > \"$HOME/forbidden-launch\"\nexit 99\n",
        ),
        ("journalctl", "#!/bin/sh\nexit 0\n"),
        (
            "omp",
            "#!/bin/sh\nprintf forbidden > \"$HOME/forbidden-launch\"\nexit 99\n",
        ),
        (
            "foot",
            "#!/bin/sh\nprintf forbidden > \"$HOME/forbidden-launch\"\nexit 99\n",
        ),
    ] {
        let path = bin.join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let config = directory.join("launch.json");
    std::fs::write(
        &config,
        serde_json::to_vec(&json!({
            "backend": env!("CARGO_BIN_EXE_herdr-trackr"),
            "dashboard": directory.join("absent-dashboard"),
            "database": directory.join("tasks.sqlite3"),
            "workdir": directory,
            "save_directory": directory.join("saves"),
            "listen": backend.address,
            "herdr_session": null,
            "title": "No desktop"
        }))
        .unwrap(),
    )
    .unwrap();
    for running in [true, false] {
        let status = json!({
            "running": running, "compatible": true, "session": null,
            "socket": directory.join("herdr.sock"),
            "status": if running { "running" } else { "not_running" },
        });
        let output = Command::new(env!("CARGO_BIN_EXE_herdr-trackr-launch"))
            .arg("--config")
            .arg(&config)
            .arg("--backend-only")
            .env_clear()
            .env("HOME", directory)
            .env("PATH", &bin)
            .env("TRACKR_TEST_HERDR_STATUS", status.to_string())
            .output()
            .unwrap();
        if running {
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        } else {
            assert!(!output.status.success());
        }
        assert!(!directory.join("forbidden-launch").exists());
    }
}

#[test]
fn stale_single_source_launcher_cannot_initialize_a_paired_installation() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let database = root.join("main.sqlite");
    let saves = root.join("saves");
    let db = rusqlite::Connection::open(&database).unwrap();
    db.execute_batch("PRAGMA user_version=2; CREATE TABLE history(id TEXT); INSERT INTO history VALUES('retained');").unwrap();
    drop(db);
    std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o600)).unwrap();
    let prior = std::fs::read(&database).unwrap();
    let exe = env!("CARGO_BIN_EXE_herdr-trackr");
    let config = json!({
        "title":"First enrollment", "backend":exe, "dashboard":exe, "listen":"127.0.0.1:0",
        "database":database, "workdir":root, "save_directory":saves, "herdr_session":null,
        "source_coexistence":{
            "legacy":{"herdr":"/stock/herdr","herdr_socket":"/stock/native.sock","sha256":"a".repeat(64)},
            "private_session":"editor","private_herdr_sha256":"b".repeat(64),
            "native_editor":{"herdr":"/private/herdr","omp":"/private/omp","herdr_socket":"/private/native.sock","owner_socket":"/private/owner.sock"}
        }
    });
    std::fs::write(root.join("launch.json"), serde_json::to_vec(&config).unwrap()).unwrap();
    // A malformed profile must not masquerade as a stale launch refusal.
    let profile = herdr_trackr::launcher::LaunchConfig::load(&root.join("launch.json")).unwrap();
    assert!(profile.source_coexistence.is_some());
    let mut child = Process(Command::new(exe).env_clear().current_dir(root)
        .arg("--database").arg(&database).arg("--workdir").arg(root)
        .arg("--save-directory").arg(&saves).args(["--listen", "127.0.0.1:0"])
        .arg("--extension-state").arg(root.join("launch.json.extension.json"))
        .stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            let diagnostic = std::io::read_to_string(child.0.stderr.take().unwrap()).unwrap();
            assert_eq!(status.code(), Some(1), "{diagnostic}");
            break;
        }
        assert!(Instant::now() < deadline, "stale launcher started a writer");
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(std::fs::read(database).unwrap(), prior);
    assert!(!saves.exists());
}

fn rpc(
    process: &mut Process,
    output: &mut impl BufRead,
    id: u64,
    method: &str,
    params: Value,
) -> Value {
    let input = process.0.stdin.as_mut().unwrap();
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
    )
    .unwrap();
    input.flush().unwrap();
    let mut line = String::new();
    assert!(
        output.read_line(&mut line).unwrap() > 0,
        "MCP exited without a response"
    );
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["id"], id);
    assert!(reply.get("error").is_none(), "{reply}");
    reply["result"].clone()
}

fn mcp_client(url: &str, project: Option<Uuid>) -> (Process, BufReader<std::process::ChildStdout>) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_herdr-trackr-mcp"));
    command.env("TASK_TRACKER_API_URL", url).env_remove("TASK_TRACKER_PROJECT_ID");
    if let Some(project) = project {
        command.env("TASK_TRACKER_PROJECT_ID", project.to_string());
    }
    let mut process = Process(command.stdin(Stdio::piped()).stdout(Stdio::piped())
        .stderr(Stdio::inherit()).spawn().unwrap());
    let output = BufReader::new(process.0.stdout.take().unwrap());
    (process, output)
}

#[test]
fn completion_check_http_and_mcp_are_explicit_read_or_candidate_only() {
    let backend = Backend::new();
    let id = backend.project_id();
    let other = Uuid::new_v4();
    let check = format!("{}/api/projects/{id}/completion-check", backend.url);
    let submit = format!("{check}/candidate");
    let client = Client::builder().timeout(Duration::from_secs(5)).build().unwrap();
    let state = json!({"project_id":id,"goals_revision":0,"checker_id":null,"criteria":null,
        "candidate_sha256":null,"status":"unconfigured","findings":null});
    assert_eq!(client.get(&check).send().unwrap().error_for_status().unwrap().json::<Value>().unwrap(), state);
    assert_eq!(client.get(format!("{}/api/projects/{other}/completion-check", backend.url)).send().unwrap().status(), 404);
    let digest = "ab".repeat(32);
    let candidate = json!({"expected_goals_revision":0,"expected_candidate_sha256":null,"candidate_sha256":digest});
    assert_eq!(client.get(format!("{check}?project_id={other}")).send().unwrap().status(), 400);
    assert_eq!(client.put(format!("{submit}?project_id={other}")).json(&candidate).send().unwrap().status(), 400);
    assert_eq!(client.put(&check).json(&json!({"status":"passed"})).send().unwrap().status(), 405);
    assert_eq!(client.put(&submit).json(&candidate).send().unwrap().status(), 409);
    for body in [
        json!([0,null,digest]),
        json!({"expected_goals_revision":0,"candidate_sha256":digest}),
        json!({"expected_goals_revision":"0","expected_candidate_sha256":null,"candidate_sha256":digest}),
        json!({"expected_goals_revision":0,"expected_candidate_sha256":"","candidate_sha256":digest}),
        json!({"expected_goals_revision":0,"expected_candidate_sha256":null,"candidate_sha256":digest.to_uppercase()}),
        json!({"expected_goals_revision":0,"expected_candidate_sha256":null,"candidate_sha256":digest,"status":"passed"}),
        json!({"expected_goals_revision":0,"expected_candidate_sha256":null,"candidate_sha256":digest,"checker_id":"worker"}),
    ] {
        assert_eq!(client.put(&submit).json(&body).send().unwrap().status(), 422, "{body}");
    }

    // An inherited project pin may not redirect either tool.
    let (mut mcp, mut output) = mcp_client(&backend.url, Some(other));
    let call = |name: &str, arguments: Value| json!({"name":name,"arguments":arguments});
    let read = rpc(&mut mcp, &mut output, 1, "tools/call", call("get_completion_check",json!({"project_id":id})));
    assert_eq!(read["structuredContent"], state);
    let write = rpc(&mut mcp, &mut output, 2, "tools/call", call("submit_completion_candidate",
        json!({"project_id":id,"candidate":candidate})));
    assert_eq!(write["isError"], true);
    assert!(write["content"][0]["text"].as_str().unwrap().contains("409"), "{write}");
    for arguments in [json!({}), json!({"project_id":id,"verdict":"passed"})] {
        let result = rpc(&mut mcp, &mut output, 3, "tools/call", call("get_completion_check",arguments));
        assert_eq!(result["isError"], true);
    }
    let tools = rpc(&mut mcp, &mut output, 4, "tools/list", json!({}));
    let tool = |name: &str| tools["tools"].as_array().unwrap().iter().find(|tool| tool["name"] == name).unwrap();
    let get = tool("get_completion_check");
    let put = tool("submit_completion_candidate");
    assert_eq!(get["inputSchema"]["required"], json!(["project_id"]));
    assert_eq!(put["outputSchema"], get["outputSchema"]);
    let body = &put["inputSchema"]["properties"]["candidate"];
    assert_eq!(body["additionalProperties"], false);
    assert_eq!(body["required"].as_array().unwrap().len(), 3);
    for field in ["expected_goals_revision", "expected_candidate_sha256", "candidate_sha256"] {
        assert!(body["required"].as_array().unwrap().contains(&json!(field)));
    }
}

#[test]
fn workspace_goals_are_revision_guarded_metadata_across_http_mcp_and_restart() {
    let mut backend = Backend::new();
    let id = backend.project_id();
    let other = Uuid::new_v4();
    let path = format!("{}/api/projects/{id}/goals", backend.url);
    let missing = format!("{}/api/projects/{other}/goals", backend.url);
    let client = Client::builder().timeout(Duration::from_secs(5)).pool_max_idle_per_host(0).build().unwrap();
    let read = || client.get(&path).send().unwrap().error_for_status().unwrap().json::<Value>().unwrap();
    let review = || client.get(format!("{path}/review")).send().unwrap()
        .error_for_status().unwrap().json::<Value>().unwrap();
    let no_decision = |revision| json!({"revision":revision,"decision_required":false,"reason":null});
    assert_eq!(review(), no_decision(0));
    assert_eq!(read(), json!({"goals":"","revision":0}));
    for body in [
        json!({}), json!(["positional",0]), json!({"goals":""}), json!({"expected_revision":0}),
        json!({"goals":null,"expected_revision":0}), json!({"goals":"x","expected_revision":"0"}),
        json!({"goals":"x","expected_revision":-1}), json!({"goals":"x","expected_revision":0.0}),
        json!({"goals":"x","expected_revision":0,"playing":true}),
        json!({"goals":"🎯".repeat(10_001),"expected_revision":0}),
    ] {
        assert_eq!(client.put(&path).json(&body).send().unwrap().status(), 422);
    }
    let clear = json!({"goals":"","expected_revision":0});
    assert_eq!(client.put(format!("{path}?project_id={other}")).json(&clear).send().unwrap().status(), 400);
    assert_eq!(client.get(&missing).send().unwrap().status(), 404);
    assert_eq!(client.put(&missing).json(&clear).send().unwrap().status(), 404);
    assert_eq!(client.get(format!("{missing}/review")).send().unwrap().status(), 404);
    assert_eq!(client.get(format!("{path}/review?project_id={other}")).send().unwrap().status(), 400);
    assert_eq!(client.put(format!("{path}/review")).json(&clear).send().unwrap().status(), 405);
    let text = format!("  \n{}\r\n", "🎯".repeat(9_995));
    assert_eq!(text.chars().count(), 10_000);
    let saved = json!({"goals":text,"revision":1});
    let (mut mcp, mut output) = mcp_client(&backend.url, Some(other));
    let catalog = rpc(&mut mcp, &mut output, 3, "tools/list", json!({}));
    let tool = |name: &str| catalog["tools"].as_array().unwrap().iter()
        .find(|tool| tool["name"] == name).unwrap();
    let setter = tool("set_project_goals");
    assert_eq!(setter["inputSchema"]["properties"]["update"]["properties"]["goals"]["maxLength"], 10_000);
    let list = &tool("create_task_list")["inputSchema"];
    assert_eq!(list["additionalProperties"], false);
    assert_eq!(list["properties"]["goals"]["maxLength"], 10_000);
    for key in ["goals", "expected_goals_revision", "model"] {
        assert!(list["required"].as_array().unwrap().contains(&json!(key)), "{key}");
    }
    for key in ["title", "description", "space_id", "space_name"] {
        assert!(list["properties"].get(key).is_none(), "{key}");
    }
    let review_tool = tool("get_project_goals_review");
    assert_eq!(review_tool["inputSchema"]["required"], json!(["project_id"]));
    for key in ["revision", "decision_required", "reason"] {
        assert!(review_tool["outputSchema"]["required"].as_array().unwrap().contains(&json!(key)), "{key}");
    }
    let oversized = rpc(&mut mcp, &mut output, 5, "tools/call", json!({
        "name":"set_project_goals","arguments":{"project_id":id,"update":{"goals":format!("{text}!"),"expected_revision":0}}
    }));
    assert_eq!(oversized["isError"], true, "{oversized}");
    assert_eq!(read(), json!({"goals":"","revision":0}));
    let unguarded = rpc(&mut mcp, &mut output, 4, "tools/call", json!({
        "name":"set_project_goals","arguments":{"project_id":id,"update":{"goals":"must not overwrite"}}
    }));
    assert_eq!(unguarded["isError"], true, "{unguarded}");
    let written = rpc(&mut mcp, &mut output, 1, "tools/call", json!({
        "name":"set_project_goals","arguments":{"project_id":id,"update":{"goals":text,"expected_revision":0}}
    }));
    assert_eq!(written["isError"], false, "{written}");
    assert_eq!(written["structuredContent"], saved);
    assert_eq!(client.put(&path).json(&clear).send().unwrap().status(), 409);
    let stale = rpc(&mut mcp, &mut output, 6, "tools/call", json!({
        "name":"set_project_goals","arguments":{"project_id":id,"update":clear}
    }));
    assert_eq!(stale["isError"], true, "{stale}");
    assert!(stale["content"][0]["text"].as_str().unwrap().contains("409"), "{stale}");

    // The planner uses the configured project (unlike the explicitly addressed goals tools).
    // A 10,000-scalar request must reach the backend CAS; neither a stale nor an
    // invalid request may generate tasks, overwrite the goals, or dispatch a model.
    let request = json!({"goals":text,"expected_goals_revision":0,"model":"provider/model",
        "task_type_preferences":{"agentic_loop":0,"prompt_user_to_complete_task":0,"ask_user":1}});
    let wrong_project = rpc(&mut mcp, &mut output, 7, "tools/call", json!({
        "name":"create_task_list","arguments":request
    }));
    assert_eq!(wrong_project["isError"], true, "{wrong_project}");
    assert!(wrong_project["content"][0]["text"].as_str().unwrap().contains("404"), "{wrong_project}");
    let (mut planner_mcp, mut planner_output) = mcp_client(&backend.url, Some(id));
    let stale_plan = rpc(&mut planner_mcp, &mut planner_output, 1, "tools/call", json!({
        "name":"create_task_list","arguments":request
    }));
    assert_eq!(stale_plan["isError"], true, "{stale_plan}");
    assert!(stale_plan["content"][0]["text"].as_str().unwrap().contains("409"), "{stale_plan}");
    let mut oversized_plan = request;
    oversized_plan["goals"] = json!(format!("{text}!"));
    let invalid = rpc(&mut planner_mcp, &mut planner_output, 2, "tools/call", json!({
        "name":"create_task_list","arguments":oversized_plan
    }));
    assert_eq!(invalid["isError"], true, "{invalid}");
    assert!(invalid["content"][0]["text"].as_str().unwrap().contains("10000"), "{invalid}");
    assert_eq!(read(), saved);
    let tasks: Value = client.get(format!("{}/api/tasks?project_id={id}", backend.url)).send().unwrap()
        .error_for_status().unwrap().json().unwrap();
    assert_eq!(tasks["tasks"], json!([]));
    backend.restart();
    assert_eq!(read(), saved);
    assert_eq!(review(), no_decision(1));
    let reviewed = rpc(&mut mcp, &mut output, 8, "tools/call", json!({
        "name":"get_project_goals_review","arguments":{"project_id":id}
    }));
    assert_eq!(reviewed["isError"], false, "{reviewed}");
    assert_eq!(reviewed["structuredContent"], no_decision(1));
    assert_eq!(client.put(&path).json(&json!({"goals":"","expected_revision":1})).send().unwrap()
        .error_for_status().unwrap().json::<Value>().unwrap(), json!({"goals":"","revision":2}));
    let read_back = rpc(&mut mcp, &mut output, 2, "tools/call", json!({
        "name":"get_project_goals","arguments":{"project_id":id}
    }));
    assert_eq!(read_back["structuredContent"], json!({"goals":"","revision":2}));
    assert_eq!(review(), no_decision(2));
    // Two editors read revision 2. Their distinct submissions must not both commit.
    let barrier = std::sync::Barrier::new(2);
    let race = |goals: &str| {
        barrier.wait();
        let response = client.put(&path).json(&json!({"goals":goals,"expected_revision":2}))
            .send().unwrap();
        (response.status().as_u16(), response.json::<Value>().unwrap())
    };
    let [a, b] = thread::scope(|threads| {
        let a = threads.spawn(|| race("Prepare the release notes."));
        let b = race("Verify the release package.");
        [a.join().unwrap(), b]
    });
    let winner = match (a.0, b.0) {
        (200, 409) => json!({"goals":"Prepare the release notes.","revision":3}),
        (409, 200) => json!({"goals":"Verify the release package.","revision":3}),
        _ => panic!("expected one commit and one conflict; got {a:?}, {b:?}"),
    };
    assert_eq!(if a.0 == 200 { a.1 } else { b.1 }, winner);
    assert_eq!(read(), winner);
    assert_eq!(review(), no_decision(3));
    let queue: Value = client.get(format!("{}/api/queue?project_id={id}", backend.url))
        .send().unwrap().error_for_status().unwrap().json().unwrap();
    assert_eq!(queue["playing"], false);
    assert_eq!(queue["active_task_ids"], json!([]));
}

#[test]
fn maintenance_hold_is_owned_global_and_durable_across_http_and_mcp() {
    let mut backend = Backend::new();
    let client = Client::builder()
        .timeout(Duration::from_secs(5))
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();
    let task: Value = client
        .post(format!("{}/api/tasks", backend.url))
        .json(&json!({"title":"Wait for maintenance", "model":"provider/model"}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let task_id = task["id"].as_str().unwrap();
    let owner = Uuid::new_v4();
    let other = Uuid::new_v4();
    let held = json!({"operation_id":owner});
    let clear = json!({"operation_id":null});
    // A stale inherited project must not scope backend-wide maintenance tools.
    let stale_project = Uuid::new_v4();
    let (mut mcp, mut output) = mcp_client(&backend.url, Some(stale_project));
    let acquired: Value = client
        .post(format!("{}/api/maintenance/acquire", backend.url))
        .json(&held)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(acquired, held);
    let replay = rpc(
        &mut mcp,
        &mut output,
        1,
        "tools/call",
        json!({"name":"acquire_maintenance","arguments":held}),
    );
    assert_eq!(replay["isError"], false, "{replay}");
    assert_eq!(replay["structuredContent"], held);
    for action in ["acquire", "release"] {
        let rejected = client
            .post(format!("{}/api/maintenance/{action}", backend.url))
            .json(&json!({"operation_id":other}))
            .send()
            .unwrap();
        assert_eq!(rejected.status(), 409);
        let rejected: Value = rejected.json().unwrap();
        assert_eq!(rejected["detail"]["code"], "maintenance_conflict");
    }
    let rejected = rpc(
        &mut mcp,
        &mut output,
        2,
        "tools/call",
        json!({"name":"release_maintenance","arguments":{"operation_id":other}}),
    );
    assert_eq!(rejected["isError"], true, "{rejected}");
    assert!(
        rejected["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("maintenance_conflict")
    );
    assert_eq!(
        client
            .get(format!(
                "{}/api/maintenance?project_id={other}",
                backend.url
            ))
            .send()
            .unwrap()
            .status(),
        400,
    );
    assert_eq!(
        client
            .post(format!("{}/api/maintenance/acquire", backend.url))
            .json(&json!({"operation_id":owner,"force":true}))
            .send()
            .unwrap()
            .status(),
        422,
    );
    let armed: Value = client
        .post(format!("{}/api/queue", backend.url))
        .json(&json!({"playing":true}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(armed["playing"], true);
    assert_eq!(armed["maintenance"], held);
    assert_eq!(armed["active_task_ids"], json!([]));
    let rejected = client
        .patch(format!("{}/api/tasks/{task_id}/status", backend.url))
        .json(&json!({"status":"doing"}))
        .send()
        .unwrap();
    assert_eq!(rejected.status(), 409);
    let rejected: Value = rejected.json().unwrap();
    assert_eq!(rejected["detail"]["code"], "maintenance_conflict");
    let tasks: Value = client
        .get(format!("{}/api/tasks", backend.url))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let unchanged = tasks["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == task["id"])
        .unwrap();
    assert_eq!(unchanged["status"], "todo");
    assert_eq!(unchanged["execution_state"], "idle");

    backend.restart();
    // Establish new client sockets after killing the old backend; this test
    // checks durable state, not delivery over a disconnected HTTP stream.
    drop(mcp);
    let (mut mcp, mut output) = mcp_client(&backend.url, Some(stale_project));
    let reopened: Value = client.get(format!("{}/api/queue", backend.url))
        .send().unwrap().error_for_status().unwrap().json().unwrap();
    assert_eq!(reopened["playing"], true);
    assert_eq!(reopened["active_task_ids"], json!([]));
    assert_eq!(reopened["maintenance"], held);
    let restored = rpc(
        &mut mcp,
        &mut output,
        3,
        "tools/call",
        json!({"name":"get_maintenance","arguments":{}}),
    );
    assert_eq!(restored["isError"], false, "{restored}");
    assert_eq!(restored["structuredContent"], held);
    let replay = rpc(
        &mut mcp,
        &mut output,
        4,
        "tools/call",
        json!({"name":"acquire_maintenance","arguments":held}),
    );
    assert_eq!(replay["isError"], false, "{replay}");
    assert_eq!(replay["structuredContent"], held);
    let rejected = client
        .patch(format!("{}/api/tasks/{task_id}/status", backend.url))
        .json(&json!({"status":"doing"}))
        .send()
        .unwrap();
    assert_eq!(rejected.status(), 409);
    let rejected: Value = rejected.json().unwrap();
    assert_eq!(rejected["detail"]["code"], "maintenance_conflict");
    // Restore desired paused intent under the hold before release; never dispatch
    // the fixture task merely to inspect global maintenance transport behavior.
    client
        .post(format!("{}/api/queue", backend.url))
        .json(&json!({"playing":false}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap();
    let released = rpc(
        &mut mcp,
        &mut output,
        5,
        "tools/call",
        json!({"name":"release_maintenance","arguments":held}),
    );
    assert_eq!(released["isError"], false, "{released}");
    assert_eq!(released["structuredContent"], clear);
    let repeated: Value = client
        .post(format!("{}/api/maintenance/release", backend.url))
        .json(&json!({"operation_id":other}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(repeated, clear);
    let paused: Value = client
        .get(format!("{}/api/queue", backend.url))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(paused["playing"], false);
    assert_eq!(paused["maintenance"], clear);
    let tasks: Value = client
        .get(format!("{}/api/tasks", backend.url))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let unchanged = tasks["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == task["id"])
        .unwrap();
    assert_eq!(unchanged["status"], "todo");
    assert_eq!(unchanged["execution_state"], "idle");
}

#[test]
fn http_and_mcp_share_validation_persistence_and_restart_state() {
    let mut backend = Backend::new();
    let client = Client::builder()
        .timeout(Duration::from_secs(5))
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();
    let (mut mcp, mut output) = mcp_client(&backend.url, None);
    let initialized = rpc(
        &mut mcp,
        &mut output,
        1,
        "initialize",
        json!({"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"regression","version":"1"}}),
    );
    assert!(initialized["capabilities"].get("tools").is_some());
    let tools = rpc(&mut mcp, &mut output, 100, "tools/list", json!({}));
    assert!(!tools["tools"].as_array().unwrap().iter()
        .any(|tool| tool["name"].as_str().unwrap().contains("workflow")));
    let retired = rpc(&mut mcp, &mut output, 101, "tools/call",
        json!({"name":"list_workflows","arguments":{}}));
    assert_eq!(retired["isError"], true);
    assert_eq!(retired["content"][0]["text"], "Unknown tool: list_workflows");
    for path in ["workflows", "workflow-runs"] {
        assert_eq!(client.get(format!("{}/api/{path}", backend.url))
            .send().unwrap().status().as_u16(), 404);
    }
    let created = rpc(
        &mut mcp,
        &mut output,
        2,
        "tools/call",
        json!({"name":"create_task","arguments":{"task":{"title":"  Cross-interface task  ","description":"  Notes  ","model":"provider/model"}}}),
    );
    assert_eq!(created["isError"], false, "{created}");
    let task = &created["structuredContent"];
    assert_eq!(task["title"], "Cross-interface task");
    assert_eq!(task["description"], "Notes");
    assert_eq!(
        backend.executor_events(),
        vec![json!({
            "operation":"provision", "task_id":task["id"],
            "model":"provider/model", "task_kind":"standard"
        })]
    );
    assert_eq!(
        client
            .post(format!("{}/api/tasks", backend.url))
            .json(&json!({
                "title": "Obsolete task kind",
                "task_kind": "meta_task"
            }))
            .send()
            .unwrap()
            .status(),
        422
    );
    let todo_config = json!({
        "type": "todo_list",
        "phases": [{
            "id": Uuid::new_v4(),
            "title": "Release",
            "items": [
                {
                    "id": Uuid::new_v4(),
                    "content": format!("Inspect {}", "界".repeat(8192)),
                    "execution": {"instructions":"Inspect","agent":"scout","model":"provider/fast"}
                },
                {
                    "id": Uuid::new_v4(),
                    "content": "Record the later manual follow-up",
                    "execution": null
                }
            ]
        }]
    });
    let todo_body = json!({
        "title": "Coordinate release",
        "model": "provider/supervisor",
        "task_kind": "standard",
        "task_config": todo_config
    });
    let mut missing_id = todo_body.clone();
    missing_id["task_config"]["phases"][0]["items"][0]
        .as_object_mut()
        .unwrap()
        .remove("id");
    let mut nil_id = todo_body.clone();
    nil_id["task_config"]["phases"][0]["id"] = json!(Uuid::nil());
    let mut duplicate_id = todo_body.clone();
    duplicate_id["task_config"]["phases"][0]["items"][1]["id"] =
        todo_config["phases"][0]["items"][0]["id"].clone();
    let mut obsolete_steps = todo_body.clone();
    obsolete_steps["task_config"] = json!({"type":"todo_list","steps":[]});
    let mut obsolete_kind = todo_body.clone();
    obsolete_kind["task_kind"] = json!("meta_task");
    obsolete_kind["task_config"] = json!({"type":"meta_task","steps":[]});
    let mut removed_kind = todo_body.clone();
    removed_kind["task_kind"] = json!("todo_list");
    for invalid in [
        missing_id,
        nil_id,
        duplicate_id,
        obsolete_steps,
        obsolete_kind,
        removed_kind,
    ] {
        assert_eq!(
            client
                .post(format!("{}/api/tasks", backend.url))
                .json(&invalid)
                .send()
                .unwrap()
                .status(),
            422
        );
        let rejected = rpc(
            &mut mcp,
            &mut output,
            20,
            "tools/call",
            json!({"name":"create_task","arguments":{"task":invalid}}),
        );
        assert_eq!(rejected["isError"], true, "{rejected}");
    }
    let todo_task: Value = client
        .post(format!("{}/api/tasks", backend.url))
        .json(&todo_body)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(todo_task["task_kind"], "standard");
    assert_eq!(todo_task["task_config"], todo_config);
    let todo_task_id = todo_task["id"].as_str().unwrap().to_owned();
    let id = task["id"].as_str().unwrap();
    let moved = client
        .patch(format!("{}/api/tasks/{id}/status", backend.url))
        .json(&json!({"status":"done"}))
        .send()
        .unwrap();
    assert_eq!(moved.status(), 200);
    let moved: Value = moved.json().unwrap();
    let same: Value = client
        .patch(format!("{}/api/tasks/{id}/status", backend.url))
        .json(&json!({"status":"done"}))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(same, moved);
    let unicode: Value = client
        .post(format!("{}/api/tasks", backend.url))
        .json(&json!({"title":"界".repeat(200)}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(unicode["title"], "界".repeat(200));
    assert_eq!(
        client
            .post(format!("{}/api/tasks", backend.url))
            .json(&json!({"title":"界".repeat(201)}))
            .send()
            .unwrap()
            .status(),
        422
    );
    assert_eq!(
        client
            .post(format!("{}/api/tasks", backend.url))
            .json(&json!({"title":"Invalid", "status":"done"}))
            .send()
            .unwrap()
            .status(),
        422
    );
    let rejected = rpc(
        &mut mcp,
        &mut output,
        3,
        "tools/call",
        json!({"name":"set_task_status","arguments":{"change":{"task_id":id,"status":"done","unexpected":true}}}),
    );
    assert_eq!(rejected["isError"], true);
    backend.restart();
    drop(mcp);
    let (mut mcp, mut output) = mcp_client(&backend.url, None);
    let listed = rpc(
        &mut mcp,
        &mut output,
        4,
        "tools/call",
        json!({"name":"list_tasks","arguments":{}}),
    );
    assert_eq!(listed["structuredContent"]["tasks"][0], moved);
    let retained_todo = listed["structuredContent"]["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["id"] == todo_task_id)
        .unwrap();
    assert_eq!(retained_todo, &todo_task);
    let response = client
        .get(format!("{}/api/tasks", backend.url))
        .send()
        .unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(
        client
            .get(format!("{}/api/tasks", backend.url))
            .header("Host", "foreign.example")
            .send()
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        client
            .post(format!("{}/api/tasks", backend.url))
            .header("Origin", "https://foreign.example")
            .json(&json!({"title":"Blocked"}))
            .send()
            .unwrap()
            .status(),
        403
    );
}

#[test]
fn insertion_order_and_duplicate_identity_survive_http_mcp_and_restart() {
    let mut backend = Backend::new();
    let client = Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let a = create_task(&client, &backend, "A");
    let b = create_task(&client, &backend, "B");
    let c = create_task(&client, &backend, "C");
    create_connection(&client, &backend, connection_configuration(&a, &[&c]));
    create_connection(&client, &backend, connection_configuration(&c, &[&b]));
    let attached_connections = connections(&client, &backend);
    let snapshot: Value = client
        .get(format!("{}/api/tasks", backend.url))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let order = json!({
        "expected_version": snapshot["ordering_version"],
        "task_ids": [c["id"], a["id"], b["id"]]
    });
    let moved: Value = client
        .put(format!("{}/api/tasks/order", backend.url))
        .json(&order)
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(moved["tasks"], json!([c, a, b]));
    assert_eq!(connections(&client, &backend), attached_connections);
    assert_eq!(
        client
            .put(format!("{}/api/tasks/order", backend.url))
            .json(&order)
            .send()
            .unwrap()
            .status(),
        409
    );
    let mut mcp = Process(
        Command::new(env!("CARGO_BIN_EXE_herdr-trackr-mcp"))
            .env("TASK_TRACKER_API_URL", &backend.url)
            .env_remove("TASK_TRACKER_PROJECT_ID")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut output = BufReader::new(mcp.0.stdout.take().unwrap());
    let duplicated = rpc(
        &mut mcp,
        &mut output,
        1,
        "tools/call",
        json!({"name":"duplicate_task","arguments":{"task_id":c["id"]}}),
    );
    assert_eq!(duplicated["isError"], false, "{duplicated}");
    let clone = &duplicated["structuredContent"];
    assert_ne!(clone["id"], c["id"]);
    assert_eq!(clone["title"], c["title"]);
    assert_eq!(clone["status"], "todo");
    let listed = rpc(
        &mut mcp,
        &mut output,
        2,
        "tools/call",
        json!({"name":"list_tasks","arguments":{}}),
    );
    assert_eq!(
        listed["structuredContent"]["tasks"],
        json!([c, clone, a, b])
    );
    let reordered = rpc(
        &mut mcp,
        &mut output,
        3,
        "tools/call",
        json!({
            "name":"reorder_tasks", "arguments":{"order":{
                "expected_version":listed["structuredContent"]["ordering_version"],
                "task_ids":[a["id"],b["id"],c["id"],clone["id"]]
            }}
        }),
    );
    assert_eq!(reordered["isError"], false, "{reordered}");
    assert_eq!(
        reordered["structuredContent"]["tasks"],
        json!([a, b, c, clone])
    );
    assert_eq!(connections(&client, &backend), attached_connections);
    backend.restart();
    let restored: Value = client
        .get(format!("{}/api/tasks", backend.url))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(restored, reordered["structuredContent"]);
    assert_eq!(connections(&client, &backend), attached_connections);
}

fn create_task(client: &Client, backend: &Backend, title: &str) -> Value {
    client
        .post(format!("{}/api/tasks", backend.url))
        .json(&json!({"title": title, "model": "provider/model"}))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
}

fn connection_configuration(source: &Value, destinations: &[&Value]) -> Value {
    json!({
        "source": {"kind": "task", "task_id": source["id"]},
        "kind": "human",
        "description": "Choose the next destination",
        "model": null,
        "human_message_mode": "written",
        "max_traversals": 17,
        "timeout_seconds": 43,
        "code": null,
        "options": destinations.iter().map(|task| json!({
            "id": uuid::Uuid::new_v4(),
            "target": {"kind": "task", "task_id": task["id"]},
            "label": task["title"],
            "condition": format!("Continue to {}", task["title"].as_str().unwrap())
        })).collect::<Vec<_>>()
    })
}

fn create_connection(client: &Client, backend: &Backend, configuration: Value) -> Value {
    let approve_code = configuration["kind"] == "linked_code";
    client
        .post(format!("{}/api/connections", backend.url))
        .json(&json!({
            "expected_revision": null,
            "configuration": configuration,
            "generation_id": null,
            "approve_code": approve_code
        }))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap()
}

fn connections(client: &Client, backend: &Backend) -> Vec<Value> {
    let listed: Value = client
        .get(format!("{}/api/connections", backend.url))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    listed["connections"].as_array().unwrap().clone()
}

fn assert_retained_revision(backend: &Backend, original: &Value) {
    // HTTP exposes only the current revision; repair consumers use this public API.
    let retained = herdr_trackr::routing::revision_in(
        &backend.directory.path().join("tasks.sqlite3"),
        backend.project_id(),
        original["id"].as_str().unwrap().parse().unwrap(),
        original["revision"].as_u64().unwrap(),
    )
    .unwrap();
    assert_eq!(serde_json::to_value(retained).unwrap(), *original);
}

#[test]
fn deleting_connected_task_prunes_all_groups_and_preserves_history_after_restart() {
    let mut backend = Backend::new();
    let client = Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let removed = create_task(&client, &backend, "Delete this connected task");
    let first_source = create_task(&client, &backend, "First inbound source");
    let second_source = create_task(&client, &backend, "Second inbound source");
    let last_source = create_task(&client, &backend, "Single destination source");
    let first_target = create_task(&client, &backend, "First retained destination");
    let second_target = create_task(&client, &backend, "Second retained destination");
    let unrelated_source = create_task(&client, &backend, "Unrelated source");
    let unrelated_target = create_task(&client, &backend, "Unrelated destination");

    let first = create_connection(
        &client,
        &backend,
        connection_configuration(&first_source, &[&first_target, &removed, &second_target]),
    );
    let second = create_connection(
        &client,
        &backend,
        connection_configuration(&second_source, &[&removed, &second_target]),
    );
    let last = create_connection(
        &client,
        &backend,
        connection_configuration(&last_source, &[&removed]),
    );
    let outbound = create_connection(
        &client,
        &backend,
        connection_configuration(&removed, &[&first_target, &second_target]),
    );
    let unrelated = create_connection(
        &client,
        &backend,
        connection_configuration(&unrelated_source, &[&unrelated_target]),
    );

    assert_eq!(
        client
            .delete(format!(
                "{}/api/tasks/{}",
                backend.url,
                removed["id"].as_str().unwrap()
            ))
            .send()
            .unwrap()
            .status(),
        204
    );
    let mut expected_first = first.clone();
    expected_first["revision"] = json!(first["revision"].as_u64().unwrap() + 1);
    expected_first["configuration"]["options"] = json!([
        first["configuration"]["options"][0],
        first["configuration"]["options"][2]
    ]);
    let mut expected_second = second.clone();
    expected_second["revision"] = json!(second["revision"].as_u64().unwrap() + 1);
    expected_second["configuration"]["options"] = json!([second["configuration"]["options"][1]]);
    let expected = vec![expected_first.clone(), expected_second, unrelated.clone()];
    assert_eq!(connections(&client, &backend), expected);

    // Use valid surviving destinations so the conflict is caused by the stale
    // revision, not validation of a reference to the deleted task.
    let mut stale_configuration = expected_first["configuration"].clone();
    stale_configuration["description"] = json!("A stale editor must not overwrite the cascade");
    stale_configuration
        .as_object_mut()
        .unwrap()
        .remove("space_id");
    let stale = client
        .put(format!(
            "{}/api/connections/{}",
            backend.url,
            first["id"].as_str().unwrap()
        ))
        .json(&json!({
            "expected_revision": first["revision"],
            "configuration": stale_configuration,
            "generation_id": null,
            "approve_code": false
        }))
        .send()
        .unwrap();
    assert_eq!(stale.status(), 409, "{}", stale.text().unwrap());
    assert_eq!(connections(&client, &backend), expected);

    backend.restart();
    assert_eq!(connections(&client, &backend), expected);
    let listed: Value = client
        .get(format!("{}/api/tasks", backend.url))
        .send()
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .unwrap();
    let expected_tasks = [
        first_source,
        second_source,
        last_source,
        first_target,
        second_target,
        unrelated_source,
        unrelated_target,
    ];
    assert_eq!(listed["tasks"], json!(expected_tasks));
    for original in [&first, &second, &last, &outbound, &unrelated] {
        assert_retained_revision(&backend, original);
    }
    assert_retained_revision(&backend, &expected_first);
}

#[test]
fn deleting_linked_code_destination_preserves_noncontiguous_scalar_choices() {
    let mut backend = Backend::new();
    let client = Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let source = create_task(&client, &backend, "Linked code source");
    let first = create_task(&client, &backend, "Scalar seven");
    let removed = create_task(&client, &backend, "Scalar twenty-three");
    let last = create_task(&client, &backend, "Scalar ninety-one");
    let code = "# trackr-returns: [0,7,23,91]\ndef choose(context):\n    return 91\n";
    let file = backend.directory.path().join("choose.py");
    std::fs::write(&file, code).unwrap();
    let mut configuration = connection_configuration(&source, &[&first, &removed, &last]);
    configuration["kind"] = json!("linked_code");
    configuration["code"] = json!({
        "language": "python",
        "entrypoint": "choose",
        "directory": null,
        "file": {"path": file.to_str().unwrap(), "sha256": ""},
        "repair_from": null,
        "returns": [0, 7, 23, 91],
        "mappings": [
            {"value": 0, "choice": "normal"},
            {"value": 7, "choice": configuration["options"][0]["id"]},
            {"value": 23, "choice": configuration["options"][1]["id"]},
            {"value": 91, "choice": configuration["options"][2]["id"]}
        ]
    });
    let original = create_connection(&client, &backend, configuration);
    assert_eq!(
        client
            .delete(format!(
                "{}/api/tasks/{}",
                backend.url,
                removed["id"].as_str().unwrap()
            ))
            .send()
            .unwrap()
            .status(),
        204
    );
    let active = connections(&client, &backend);
    assert_eq!(active.len(), 1);
    let updated = &active[0];
    assert_eq!(updated["id"], original["id"]);
    assert_eq!(
        updated["revision"],
        original["revision"].as_u64().unwrap() + 1
    );
    assert_eq!(
        updated["configuration"]["options"],
        json!([
            original["configuration"]["options"][0],
            original["configuration"]["options"][2]
        ])
    );
    assert_eq!(updated["code"], code);
    assert_eq!(updated["code_sha256"], original["code_sha256"]);
    for field in [
        "source",
        "kind",
        "description",
        "max_traversals",
        "timeout_seconds",
    ] {
        assert_eq!(
            updated["configuration"][field],
            original["configuration"][field]
        );
    }
    for field in [
        "language",
        "entrypoint",
        "directory",
        "file",
        "repair_from",
        "returns",
    ] {
        assert_eq!(
            updated["configuration"]["code"][field],
            original["configuration"]["code"][field]
        );
    }
    let current: herdr_trackr::routing::Configuration =
        serde_json::from_value(updated["configuration"].clone()).unwrap();
    current.validate().unwrap();
    let contract = current.code.as_ref().unwrap();
    assert_eq!(contract.choice("0").unwrap(), "normal");
    assert_eq!(contract.choice("23").unwrap(), "normal");
    assert_eq!(
        contract.choice("7").unwrap(),
        original["configuration"]["options"][0]["id"]
            .as_str()
            .unwrap()
    );
    assert_eq!(
        contract.choice("91").unwrap(),
        original["configuration"]["options"][2]["id"]
            .as_str()
            .unwrap()
    );
    assert!(contract.mappings.iter().all(|mapping| {
        mapping.choice
            != original["configuration"]["options"][1]["id"]
                .as_str()
                .unwrap()
    }));
    assert!(contract.choice("1").is_err());
    assert!(contract.choice("2").is_err());

    backend.restart();
    assert_eq!(connections(&client, &backend), active);
    assert_retained_revision(&backend, &original);
    assert_retained_revision(&backend, updated);
}

#[test]
fn provider_policy_waits_for_authenticated_socket_handover() {
    let directory = tempfile::Builder::new().prefix("owner-").tempdir_in("/tmp").unwrap();
    std::fs::write(directory.path().join("context.ts"), include_str!("../assets/omp_context.ts")).unwrap();
    let harness = directory.path().join("handover.ts");
    std::fs::write(&harness, r#"
import assert from "node:assert/strict";
import { generateKeyPairSync, sign } from "node:crypto";
import { chmodSync, readFileSync } from "node:fs";
import { createServer } from "node:net";
import { once } from "node:events";
import { installContext } from "./context.ts";

const directory = import.meta.dir;
const birth = pid => readFileSync(`/proc/${pid}/stat`, "utf8").split(") ").at(-1).split(" ")[19];
const { privateKey, publicKey } = generateKeyPairSync("ed25519");
const contextVerifyKey = publicKey.export({ type:"spki", format:"der" }).subarray(-32).toString("hex");
const original = Bun.spawn(["/bin/sleep", "30"]);
const config = {directory, backendPid: original.pid, backendStartTicks: birth(original.pid), contextVerifyKey};
let read, instance = "retired";
const identity = () => ({session_id:"session", instance_id:instance});
const close = installContext(config, {
    version:"trackr.context/1", available:()=>true, ownerReconnectScopes:true,
    installOwner:fn=>{read=fn}, ownerSample:()=>{throw Error("unexpected operator sample")},
}, identity, ()=>false);
original.kill();
await original.exited;
assert.ok(close?.reconnect);

// Both calls precede socket publication. Only the still-current reader may
// disclose origins, even though both wait for the same replacement backend.
const stale = assert.rejects(read("session", [{origin_id:"old", text:"stale"}]), /session changed/);
instance = "current";
const origins = [{origin_id:"new", text:"current"}];
const pending = read("session", origins);
const requests = [];
async function listen(name, reply) {
    const path = `${directory}/${name}.sock`;
    const server = createServer(socket => {
        let input = "";
        socket.on("data", data => {
            input += data;
            if(input.endsWith("\n"))socket.end(JSON.stringify(reply(JSON.parse(input)))+"\n");
        });
    });
    server.listen(path);
    await once(server, "listening");
    chmodSync(path, 0o600);
    return server;
}
const owner = await listen("owner-context", request => {
    assert.equal(request.instance_id, instance);
    assert.equal(request.op, "policy");
    requests.push(request.origins);
    return {v:request.v, document:{notes:[], exclusions:[], revision:7}};
});
const rekey = await listen("ctx-rekey", ({v,nonce}) => {
    const ticks = birth(process.pid);
    const transcript = JSON.stringify([v,nonce,"session",instance,process.pid,ticks,process.pid,ticks]);
    return {v,signature:sign(null,Buffer.from(transcript),privateKey).toString("hex")};
});
await close.enroll();
const binding = await pending;
await stale;
assert.equal(binding.document.revision, 7);
assert.equal(binding.instance, instance);
assert.deepEqual(requests, [[], origins]);
owner.close();
await once(owner, "close");
const cancelled = assert.rejects(read("session", origins), /session changed/);
close();
await cancelled;
rekey.close();
"#).unwrap();
    let output = Command::new("omp")
        .env("BUN_BE_BUN", "1")
        .arg(harness)
        .output()
        .expect("The installed OMP/Bun runtime is required for the owner contract");
    assert!(output.status.success(), "Owner handover failed:\n{}", String::from_utf8_lossy(&output.stderr));
}

#[test]
fn managed_bridge_dispatch_is_modal_independent_and_never_replays_a_run() {
    let directory = tempfile::tempdir().unwrap();
    let bridge = directory.path().join("bridge.ts");
    std::fs::write(&bridge, include_str!("../assets/omp_bridge.ts")).unwrap();
    std::fs::write(directory.path().join("context.ts"), include_str!("../assets/omp_context.ts")).unwrap();
    std::fs::write(
        directory.path().join("questions.ts"),
        include_str!("../assets/omp_questions.ts"),
    )
    .unwrap();
    std::fs::write(
        directory.path().join("todos.ts"),
        include_str!("../assets/omp_todos.ts"),
    )
    .unwrap();
    std::fs::write(
        directory.path().join("screenshots.ts"),
        include_str!("../assets/omp_screenshots.ts"),
    )
    .unwrap();
    let harness = directory.path().join("bridge-contract.ts");
    std::fs::write(
        &harness,
        r#"
import assert from "node:assert/strict";
import { existsSync, mkdirSync, readFileSync, unlinkSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { createConnection } from "node:net";
import bridge from "./bridge.ts";

const root = process.argv[2];
const taskId = "11111111-1111-4111-8111-111111111111";
const schema = new Proxy(() => schema, { get: () => schema });
// Question transport is not exercised here; any publication from these
// unattended dispatch scenarios is a regression. Live question arbitration is
// covered against the real backend separately.
globalThis.fetch = async (url, options) => {
    if (new URL(url).pathname === "/api/presence") return Response.json({ mode: "active" });
    if (new URL(url).pathname.match(/^\/api\/question-sessions\/[^/]+\/close$/)) return Response.json({});
    assert.equal(new URL(url).pathname, "/api/question-sessions");
    assert.equal(options.method, "POST");
    return new Response(options.body, {
        status: 200, headers: { "content-type": "application/json" },
    });
};
class NativeAskMetadata {
    label = "Ask";
    description = "Ask for human input";
    parameters = schema;
}
const completed = { messages: [{
    role: "assistant", provider: "provider", model: "model", stopReason: "stop",
    content: [{ type: "text", text: "verified result" }],
}] };

function gate() {
    let deferred;
    const listeners = new Set();
    return {
        get paused() { return deferred !== undefined; },
        pause() {
            if (deferred) return false;
            deferred = Promise.withResolvers();
            for (const listener of listeners) listener(true);
            return true;
        },
        resume() {
            const previous = deferred;
            if (!previous) return;
            deferred = undefined;
            // Match native ordering: old promise resolves before synchronous
            // listeners; waitUntilResumed must recheck any reacquired hold.
            previous.resolve();
            for (const listener of listeners) listener(false);
        },
        onChange(listener) {
            listeners.add(listener);
            return () => listeners.delete(listener);
        },
        async waitUntilResumed(signal) {
            while (deferred) {
                if (signal?.aborted) return;
                const resumed = deferred.promise;
                if (!signal) {
                    await resumed;
                    continue;
                }
                const aborted = Promise.withResolvers();
                const onAbort = () => aborted.resolve();
                signal.addEventListener("abort", onAbort, { once: true });
                try {
                    await Promise.race([resumed, aborted.promise]);
                } finally {
                    signal.removeEventListener("abort", onAbort);
                }
            }
        },
    };
}

// Model/tool boundaries belong to OMP, not extension callback timeouts.
async function nextOperation(gate, signal, operations, name) {
    await gate.waitUntilResumed(signal);
    if (!signal.aborted) operations.push(name);
}

async function promptly(promise) {
    let timer;
    try {
        return await Promise.race([
            promise,
            new Promise((_, reject) => {
                timer = setTimeout(() => reject(new Error("managed callback blocked on native pause")), 1000);
            }),
        ]);
    } finally {
        clearTimeout(timer);
    }
}
function fixture(name, input = ["text", "image"], pauseGate = gate(), freshProcess = true, watchdog) {
    if (freshProcess) {
        delete globalThis[Symbol.for("herdr-trackr.questions.v2")];
        delete globalThis[Symbol.for("herdr-trackr.todos.v2")];
        delete globalThis[Symbol.for("herdr-trackr.screenshots.v2")];
    }
    const directory = watchdog?.config?.directory ?? join(root, name);
    if (!watchdog?.config?.directory) mkdirSync(directory);
    const handlers = new Map();
    const tools = new Map();
    const prompts = [];
    const timers = new Set();
    let activeTools = ["ask", "task", "wait", "read", "inspect_tool_access", "submit_goal_outcome"];
    const roster = new Map(["read", "write", "edit", "task", "wait"].map(name =>
        [name, { name, sourceInfo: { source: "builtin", path: `<builtin:${name}>` } }]));
    let idle = true;
    let pending = false;
    const abort = new AbortController();
    let aborts = 0;
    let shutdowns = 0;
    const ui = { overlay: "Usage", draft: "keep this draft", history: ["previous turn"] };
    const ctx = {
        hasUI: true,
        agent: { kind: "main", id: "Main", name: "main", depth: 0 },
        cwd: directory,
        sessionManager: {
            getSessionId: () => "owned-session",
            getSessionFile: () => join(directory, "owned-session.jsonl"),
            getLeafId: () => "fixture-branch-witness",
            getBranch: () => prompts.map((content, index) => ({ id: String(index), type: "message", message: { role: "user", content } })),
        },
        model: { provider: "provider", id: "model", input },
        isIdle: () => idle,
        hasPendingMessages: () => pending,
        setInterval: callback => { timers.add(callback); return callback; },
        clearTimer: callback => { timers.delete(callback); },
        // Bottom widgets must not touch the composer draft or modal ownership.
        ui: new Proxy(ui, { get(_target, key) {
            if (key === "setWidget" || key === "setStatus" || key === "notify") return () => {};
            throw new Error("dispatch touched the composer or modal");
        } }),
        abort() { aborts++; abort.abort(); },
        shutdown() { shutdowns++; },
    };
    bridge({
        zod: schema,
        pi: { AskTool: NativeAskMetadata, settings: {} },
        getSessionName: () => name,
        on: (name, callback) => handlers.set(name, [...(handlers.get(name) ?? []), callback]),
        registerCommand: () => {},
        registerTool: tool => {
            tools.set(tool.name, tool);
            roster.set(tool.name, { name: tool.name, sourceInfo: { source: "extension", path: join(directory, "bridge.ts") } });
        },
        getActiveTools: () => activeTools,
        getAllTools: () => [...roster.values()],
        setActiveTools: async value => { activeTools = value; },
        setHumanInteractionPolicy: () => {},
        sendUserMessage: prompt => { prompts.push(prompt); },
    }, { directory, apiUrl: "http://127.0.0.1:1", ...watchdog?.config }, pauseGate,
       watchdog && { version: "trackr.context/1", available: () => true,
           send: async (_scope, prompt) => { prompts.push(prompt); return true; },
           open: watchdog.open });
    const emit = async (name, event = {}, context = ctx) => {
        if (name === "before_agent_start") event = { systemPrompt: [], ...event };
        let result;
        for (const handler of handlers.get(name) ?? []) {
            const value = await promptly(handler(event, context));
            if (value !== undefined) result = value;
        }
        return result;
    };
    const command = (runId, changes = {}) => ({
        runId, taskId, sessionId: "owned-session", pid: process.pid,
        model: "provider/model", prompt: "Run the exact configured step with @task.", images: [],
        expiresAt: Date.now() + 30_000, mode: "task", allowHumanInput: false, ...changes,
    });
    let currentCommand;
    const control = (changes = {}) => writeFileSync(join(directory, "pause.json"), JSON.stringify({
        runId: currentCommand.runId, taskId: currentCommand.taskId,
        sessionId: currentCommand.sessionId, pid: currentCommand.pid,
        quotaPaused: false, dispatchPaused: false, expiresAt: Date.now() + 5000, ...changes,
    }));
    return {
        directory, prompts, tools, roster, ui, ctx, emit, command, control, gate: pauseGate, signal: abort.signal,
        enableTool: name => { activeTools = [...activeTools, name]; },
        get aborts() { return aborts; },
        get shutdowns() { return shutdowns; },
        tick: async () => {
            for (const callback of [...timers]) await promptly(callback());
        },
        write: value => {
            currentCommand = value;
            control();
            writeFileSync(join(directory, "command.json"), JSON.stringify(value));
        },
        read: name => JSON.parse(readFileSync(join(directory, name), "utf8")),
        exists: name => existsSync(join(directory, name)),
        idle: value => { idle = value; },
        pending: value => { pending = value; },
    };
}

const first = "a".repeat(32);
const second = "b".repeat(32);
// The same private bridge is also a regular interactive terminal when no
// command owns it. An outage cannot seize native dialogs or the pause gate.
const onlineFetch = globalThis.fetch;
for (const onlineAtStartup of [true, false]) {
    const idle = fixture(`offline-idle-${onlineAtStartup}`);
    const disconnect = () => { globalThis.fetch = async () => { throw new TypeError("backend stopped"); }; };
    if (!onlineAtStartup) disconnect();
    try {
        await idle.emit("session_start");
        disconnect();
        await idle.tick();
        assert.equal(idle.gate.paused, false);
        assert.equal(await idle.emit("input", { source: "interactive", text: "/exit" }), undefined);
        assert.equal(await idle.emit("before_agent_start", { prompt: "Manual conversation" }), undefined);
        assert.equal(await idle.emit("tool_call", { toolName: "ask" }), undefined);
        const answer = { content: [], details: { local: true } };
        assert.equal(await idle.tools.get("ask").execute("manual", {}, undefined, undefined,
            { ...idle.ctx, invokeTool: async () => answer }), answer);
        assert.equal(idle.prompts.length, 0);
        assert.equal(idle.exists("ready.json"), onlineAtStartup);
        if (!onlineAtStartup) {
            assert.equal(idle.exists("bridge-error.json"), true);
            idle.write(idle.command(first));
            await idle.tick();
            assert.equal(idle.prompts.length, 0, "failed enrollment cannot accept later managed work");
        }
    } finally {
        await idle.emit("session_shutdown");
        globalThis.fetch = onlineFetch;
    }
}
const goal = { outcome: "partial", reason: "One item remains", evidence: "Three items checked", replay_safe: false };
const submit = (f, params, ctx = f.ctx) => f.tools.get("submit_goal_outcome").execute("goal", params, f.signal, undefined, ctx);
const probeName = "inspect_tool_access";
const probe = (f, params, ctx = f.ctx, signal = f.signal) =>
    f.tools.get(probeName).execute("probe", params, signal, undefined, ctx);
const inspect = async (f, tool, path) => {
    const params = path === undefined ? { tool } : { tool, path };
    assert.equal(await f.emit("tool_call", { toolName: probeName, toolCallId: "probe", input: params }), undefined);
    const result = await probe(f, params);
    assert.deepEqual(JSON.parse(result.content[0].text), result.details);
    if (path === undefined) {
        assert.equal(result.details.target_permission, "unknown");
        assert.equal(Object.hasOwn(result.details, "target_reason"), false);
    } else {
        assert.equal(result.details.path, path);
        assert.equal(typeof result.details.target_reason, "string");
        assert.ok(result.details.target_reason.trim());
    }
    assert.equal(result.details.tool, tool);
    return result.details;
};
// The original performs one admitted native write. A fresh diagnostic on the
// same root may compare that pinned leaf but cannot run even a generic read.
for (const changed of [false,true]) {
    const f = fixture("checkpoint-" + changed), ids = {projectId:crypto.randomUUID(),runtimeId:crypto.randomUUID(),
        occupancyId:crypto.randomUUID(),attemptId:crypto.randomUUID(),goalReportRequired:true};
    const target = "receipt.txt", content = "private proof bytes";
    f.enableTool("write");
    f.enableTool("inspect_attempt_checkpoint");
    f.ctx.inspectFileApproval = () => ({policy:"allow",reason:"fixture"});
    // Also exercise a no-op write: matching goal state, no repair credit.
    if (changed) writeFileSync(join(f.directory,target),content);
    await f.emit("session_start");
    f.write(f.command(first,ids)); await f.tick();
    await f.emit("before_agent_start",{prompt:f.prompts.at(-1)}); await f.emit("agent_start");
    const write = {toolName:"write",toolCallId:"one",input:{path:target,content}};
    assert.equal(await f.emit("tool_call",write),undefined);
    assert.equal(f.read(`effect-${first}.json`).checkpoint.class,"unknown_dispatch");
    writeFileSync(join(f.directory,target),content);
    await f.emit("tool_execution_end",{...write,isError:false});
    const checkpoint = f.read(`effect-${first}.json`).checkpoint;
    assert.equal(checkpoint.changed,!changed);
    assert.equal(checkpoint.class,"committed_action");
    assert.ok(!JSON.stringify(checkpoint).includes(content));
    await f.emit("agent_end",{messages:[{role:"assistant",provider:"provider",model:"model",content:[],stopReason:"error"}]});
    assert.equal(f.read(`completion-${first}.json`).goalReport,null);
    const fresh=crypto.randomUUID();
    f.write(f.command(second,{...ids,attemptId:fresh,mode:"diagnostic",originalAttempt:ids.attemptId,checkpoint}));
    await f.tick(); await f.emit("before_agent_start",{prompt:f.prompts.at(-1)}); await f.emit("agent_start");
    for (const toolName of ["bash","write","edit","read","eval","task","ask","submit_task_list","inspect_tool_access"])
        assert.equal((await f.emit("tool_call",{toolName,input:{}})).block,true,toolName);
    assert.equal((await f.emit("before_subagent_spawn",{})).block,true);
    const inspectPoint = () => f.tools.get("inspect_attempt_checkpoint").execute("fixed",{},f.signal,undefined,f.ctx);
    f.control({quotaPaused:true}); await assert.rejects(inspectPoint); f.control();
    if (changed) writeFileSync(join(f.directory,target),"different");
    const seen = (await inspectPoint()).details;
    assert.equal(seen.observed,changed ? "unverified" : "matches");
    const payload = {attempt_id:fresh,outcome:"succeeded",reason:"Verified original goal",evidence:"Checked the enrolled effect",replay_safe:false};
    if (changed) await assert.rejects(submit(f,payload)); else await submit(f,payload);
    await f.emit("agent_end",completed);
    assert.deepEqual(f.read(`completion-${second}.json`).diagnostic,{originalAttempt:ids.attemptId,matched:!changed});
    assert.equal(readFileSync(join(f.directory,target),"utf8"),changed ? "different" : content);
    await f.emit("session_shutdown");
}
{
    const f=fixture("no-tools-provider-error");
    await f.emit("session_start");
    f.write(f.command(first,{goalReportRequired:true,attemptId:crypto.randomUUID()}));
    await f.tick(); await f.emit("before_agent_start",{prompt:f.prompts.at(-1)}); await f.emit("agent_start");
    await f.emit("agent_end",{messages:[{role:"assistant",provider:"provider",model:"model",content:[],stopReason:"error"}]});
    assert.equal(f.read(`completion-${first}.json`).effectCheckpoint.class,"unknown_dispatch");
    await f.emit("session_shutdown");
}
{
    const f=fixture("locally-refused-before-prompt",["text"]);
    await f.emit("session_start");
    f.write(f.command(first,{goalReportRequired:true,attemptId:crypto.randomUUID(),runtimeId:crypto.randomUUID(),
        occupancyId:crypto.randomUUID(),images:[{type:"image",mimeType:"image/png",data:"YQ=="}]}));
    await f.tick(); await f.tick();
    assert.equal(f.prompts.length,0);
    assert.equal(f.read(`effect-${first}.json`).refusedBeforePrompt,true);
    assert.equal(f.read(`effect-${first}.json`).checkpoint.class,"pre_send");
    await f.emit("session_shutdown");
}
{
    const recovery = fixture("access-probe-recovery", undefined, undefined, true, { config: { recovery: true } });
    assert.equal(recovery.tools.has(probeName), false, "incident enrollment must not add an inspection tool");
}
{
    const f = fixture("reported-goal");
    await f.emit("session_start");
    for (const run of [first, second]) {
        const cmd = f.command(run, { attemptId: run, goalReportRequired: true, allowHumanInput: run === first });
        const payload = { ...goal, attempt_id: run };
        f.write(cmd);
        await f.tick();
        const prompt = f.prompts.at(-1);
        const prepared = await f.emit("before_agent_start", { prompt, systemPrompt: ["native policy"] });
        assert.ok(!prompt.includes("submit_goal_outcome"));
        assert.ok(prepared.systemPrompt.some(s => s.includes("attempt_id " + run)));
        assert.ok(prepared.systemPrompt.some(s => s.includes("inspect_tool_access")));
        await assert.rejects(probe(f, { tool: "read" })); // Not started yet.
        await f.emit("agent_start");
        unlinkSync(join(f.directory, "command.json")); // Executor consumes dispatch after start acknowledgement.
        if (run === first) assert.equal((await inspect(f, "ask")).trackr_gate, "conditional");
        if (run === second) {
            for (const [tool, registered, active, gate] of [
                ["read", true, true, "no_role_restriction"], ["write", true, false, "no_role_restriction"],
                ["absent", false, false, "no_role_restriction"], ["ask", true, true, "blocked"],
                ["submit_goal_outcome", true, true, "conditional"], ["submit_task_list", true, false, "blocked"],
            ]) {
                const result = await inspect(f, tool);
                assert.deepEqual([result.registered, result.active, result.trackr_gate], [registered, active, gate]);
            }
            const path = " subdir/target with spaces ";
            const query = { tool: "read", path };
            assert.equal(f.tools.get(probeName).approval, "read", "inspection must go through native read-tier approval");
            assert.equal((await inspect(f, "read", path)).target_permission, "unknown", "old OMP has no authority");
            let decision;
            const queried = [];
            f.ctx.inspectFileApproval = (tool, target) => {
                queried.push([tool, target]);
                return decision;
            };
            assert.equal((await inspect(f, "write", path)).target_permission, "unknown", "inactive builtin");
            assert.equal((await inspect(f, "task", path)).target_permission, "unknown", "not a file tool");
            const read = f.roster.get("read");
            f.roster.set("read", { name: "read", sourceInfo: { source: "extension", path: "foreign" } });
            assert.equal((await inspect(f, "read", path)).target_permission, "unknown");
            f.roster.set("other-registration", read);
            assert.equal((await inspect(f, "read", path)).target_permission, "unknown", "ambiguous provenance");
            f.roster.delete("other-registration");
            f.roster.set("read", read);
            await inspect(f, "read");
            assert.deepEqual(queried, [], "unsupported or name-only probes must not ask for a path decision");
            f.enableTool("write");
            f.enableTool("edit");
            for (const tool of ["read", "write", "edit"]) {
                for (const policy of ["allow", "prompt", "deny", "unknown"]) {
                    decision = { policy, reason: `native reason for ${policy}` };
                    const result = await inspect(f, tool, path);
                    assert.deepEqual([result.trackr_gate, result.target_permission, result.target_reason],
                        ["no_role_restriction", policy, decision.reason]);
                    assert.deepEqual(queried.pop(), [tool, path], "pass exact path bytes, never rewrite the target");
                    assert.equal(queried.length, 0, "one lookup and no grant");
                }
            }
            for (decision of [undefined, { policy: "yes", reason: "unknown policy" }, { policy: "allow", reason: "" }])
                assert.equal((await inspect(f, "read", path)).target_permission, "unknown", "malformed native decision");
            f.ctx.inspectFileApproval = () => { throw new Error("host unavailable"); };
            assert.equal((await inspect(f, "read", path)).target_permission, "unknown");
            f.ctx.inspectFileApproval = async () => {
                f.control({ expiresAt: Date.now() - 1 });
                return { policy: "allow", reason: "before expiry" };
            };
            await assert.rejects(probe(f, query), /live, unpaused/);
            f.control();
            f.ctx.inspectFileApproval = async () => {
                f.roster.delete("read");
                return { policy: "allow", reason: "before removal" };
            };
            assert.equal((await inspect(f, "read", path)).target_permission, "unknown");
            f.roster.set("read", read);
            delete f.ctx.inspectFileApproval;
            f.roster.values = () => { throw new Error("Registry metadata unavailable"); };
            const unknown = await inspect(f, "read");
            assert.equal(unknown.registered, null);
            assert.equal(unknown.active, true);
            delete f.roster.values;
            for (const params of [{}, { tool: "read", content: "no execution arguments" }, { tool: "read", path: " " },
                { tool: "read", path: "/bad\0path" }, { tool: "read", path: [path] }, { tool: "../target" }, { tool: 123 }])
                await assert.rejects(probe(f, params));
            await assert.rejects(probe(f, query, f.ctx, AbortSignal.abort()));
            for (const ctx of [{ ...f.ctx, hasUI: false }, { ...f.ctx, sessionManager: { getSessionId: () => "foreign" } }]) {
                await assert.rejects(probe(f, query, ctx));
                assert.equal((await f.emit("tool_call", { toolName: probeName }, ctx)).block, true);
            }
            await assert.rejects(submit(f, { ...payload, attempt_id: first }));
            await assert.rejects(submit(f, payload, { ...f.ctx, hasUI: false }));
            await assert.rejects(submit(f, payload, { ...f.ctx, sessionManager: { getSessionId: () => "foreign" } }));
            f.prompts.push("unrelated manual prompt");
            await assert.rejects(submit(f, payload));
            await assert.rejects(probe(f, { tool: "read" }));
            f.prompts.pop();
            for (const mismatch of [{ runId: first }, { taskId: "foreign" }, { sessionId: "foreign" }, { pid: process.pid + 1 }]) {
                f.control(mismatch);
                await assert.rejects(probe(f, { tool: "read" }));
                await assert.rejects(submit(f, payload));
            }
            f.control({ expiresAt: Date.now() - 1 });
            await assert.rejects(probe(f, { tool: "read" }));
            for (const paused of [{ quotaPaused: true }, { dispatchPaused: true }]) {
                f.control(paused);
                await assert.rejects(probe(f, { tool: "read" }));
            }
            f.control({ expiresAt: Date.now() - 1 });
            await assert.rejects(submit(f, payload));
            f.control();
            for (const invalid of [{ reason: " " }, { evidence: "茶".repeat(1667) }, { reason: "茶".repeat(167) },
                { replay_safe: undefined }, { outcome: "complete" }, { extra: true }])
                await assert.rejects(submit(f, { ...payload, ...invalid }));
            await submit(f, { ...payload, reason: "  " + goal.reason });
            await submit(f, payload);
            assert.equal((await f.emit("tool_call", { toolName: probeName })).block, true);
            await assert.rejects(probe(f, query), /final result/);
            await assert.rejects(submit(f, { ...payload, outcome: "succeeded" }));
        }
        await f.emit("agent_end", completed);
        const receipt = f.read(`completion-${run}.json`);
        assert.equal(receipt.attemptId, run);
        assert.deepEqual(receipt.goalReport, run === first ? null : goal);
        await assert.rejects(submit(f, payload));
        await assert.rejects(probe(f, { tool: "read" }));
    }
    await f.emit("session_shutdown");
}
for (const mode of ["task", "list", "loop"]) {
    const f = fixture("outside-goal-contract-" + mode);
    await f.emit("session_start");
    f.write(f.command(first, { mode, attemptId: first, goalReportRequired: false }));
    await f.tick();
    await f.emit("before_agent_start", { prompt: f.prompts[0], systemPrompt: [] });
    await f.emit("agent_start");
    await assert.rejects(submit(f, { ...goal, attempt_id: first }));
    await assert.rejects(probe(f, { tool: "read" }));
    assert.equal((await f.emit("tool_call", { toolName: probeName })).block, true);
    f.ctx.inspectFileApproval = () => ({ policy: "prompt", reason: "owning root must prompt" });
    assert.equal((await inspect(f, "read", "report.txt")).target_permission, "prompt");
    f.control({ dispatchPaused: true });
    await assert.rejects(probe(f, { tool: "read", path: "report.txt" }), /unpaused/);
    f.control();
    if (mode !== "task") {
        const [tool, params] = mode === "list" ? ["submit_task_list", { items: [{ title: "One", taskKind: "standard" }] }]
            : ["submit_loop_status", { outcome: "complete", evidence: "Checked" }];
        await f.tools.get(tool).execute("final", params, f.signal, undefined, f.ctx);
        await assert.rejects(probe(f, { tool: "read", path: "report.txt" }), /final result/);
    }
    await f.emit("session_shutdown");
}
// Rebind the private bridge like a native headless task: same run scope, independent registry/session/approval.
function childFixture(f, id, name) {
    const child = fixture(id, undefined, f.gate, false, { config: { directory: f.directory } });
    child.ctx.hasUI = false;
    child.ctx.agent = { kind: "sub", id, name, parentId: f.ctx.agent.id, depth: 1 };
    child.ctx.sessionManager.getSessionId = () => `session-${id}`;
    return child;
}
for (const mode of ["todo_setup", "todo_item", "assigned_todo_item"]) {
    const f = fixture(mode);
    let revision = "before", applied = 0;
    const item = "Verify the report";
    const proof = () => ({ sourceInstanceId: "source", sessionId: "owned-session", branchId: "branch",
        revision, generationId: "generation", sourceEntryId: "entry-" + revision });
    const snapshot = () => ({ ...proof(), sessionFile: f.ctx.sessionManager.getSessionFile(), protocolVersion: 1,
        durability: "committed", error: null, present: true, phases: [{ name: "Plan", tasks: [
            { content: item, status: applied > 0 ? "in_progress" : "pending" }
        ] }] });
    f.ctx.todos = { snapshot, apply: request => {
        assert.deepEqual(request.operation, { op: "start", task: item });
        ++applied;
        revision = "started";
        return { requestId: request.requestId, outcome: "applied", acceptedSourceEntryId: proof().sourceEntryId, snapshot: snapshot() };
    } };
    const execution = mode === "assigned_todo_item" ? { name: "Worker", agent: "scout", model: "provider/model", instructions: "Read report" } : null;
    const assignment = mode === "todo_setup" ? { mode, todoPlan: [{ phase: "Plan", items: [item] }] }
        : { mode: "todo_item", todoProof: proof(), todoItem: { content: item, context: "", execution } };
    globalThis.fetch = async (url, options) => {
        const path = new URL(url).pathname;
        if (!path.startsWith("/api/todo-sources")) return onlineFetch(url, options);
        if (path.endsWith("/poll")) return Response.json({ commands: [] });
        if (path.endsWith("/close")) return Response.json({});
        assert.equal(path, "/api/todo-sources");
        const request = JSON.parse(options.body);
        return Response.json({ id: request.source_id, sequence: request.sequence });
    };
    try {
        await f.emit("session_start");
        f.write(f.command(first, assignment));
        await f.tick();
        await f.emit("before_agent_start", { prompt: f.prompts[0] });
        await f.emit("agent_start");
        const query = { tool: "read", path: "report.txt" };
        const call = { toolName: probeName, input: query };
        assert.equal((await f.emit("tool_call", call)).block, true);
        await assert.rejects(probe(f, query));
        if (mode !== "todo_setup") {
            const transition = op => f.tools.get("transition_todo_item").execute("transition", { op }, f.signal, undefined, f.ctx);
            await transition("start");
            f.ctx.inspectFileApproval = () => ({ policy: "deny", reason: "root policy" });
            if (execution) {
                assert.equal((await f.emit("tool_call", call)).block, true, "dispatch-only TODO root");
                await assert.rejects(probe(f, query));
                assert.equal(await f.emit("tool_call", { toolName: "task", input: { tasks: [
                    { name: execution.name, agent: execution.agent, task: execution.instructions }
                ] } }), undefined);
                const child = childFixture(f, "Worker", "scout");
                await child.emit("session_start");
                child.ctx.inspectFileApproval = () => ({ policy: "prompt", reason: "child policy" });
                assert.equal((await inspect(child, query.tool, query.path)).target_permission, "prompt");
                await child.emit("session_shutdown");
            } else {
                assert.equal((await inspect(f, query.tool, query.path)).target_permission, "deny");
                revision = "out-of-band-change";
                assert.equal((await f.emit("tool_call", call)).block, true);
                await assert.rejects(probe(f, query), /plan changed/);
                revision = "started";
                await transition("done");
                await assert.rejects(probe(f, query), /final result/);
            }
        }
        assert.equal(applied, mode === "todo_setup" ? 0 : 1, "only native startup changed the TODO");
    } finally {
        await f.emit("session_shutdown");
        globalThis.fetch = onlineFetch;
    }
}
const childPlan = [
    { name: "Check", agent: "custom-review", task: "Verify the Unicode 茶 receipt." },
    { name: "Inspect", agent: "scout", task: "Inspect the report." },
];
const dispatchInput = { context: "Trackr configured assignments", tasks: childPlan.map(c => ({
    ...c, solutionSpace: "Follow the authored assignment",
})) };
const singleResults = childPlan.map((child, index) => ({ id: child.name + "-2", index,
    agent: child.agent, assignment: child.task, task: child.task, exitCode: 0, output: "Native result" }));
for (const scenario of ["complete", "partial", "mismatch", "failed", "aborted", "wrong-call", "root-only", "reloaded"]) {
    const f = fixture("configured-children-" + scenario);
    await f.emit("session_start");
    f.write(f.command(first, { mode: "subagents", agents: childPlan, attemptId: first, goalReportRequired: true }));
    if (scenario === "reloaded") writeFileSync(join(f.directory, `dispatch-${first}.json`), "{}");
    await f.tick();
    if (scenario === "reloaded") {
        assert.equal(f.prompts.length, 0);
        assert.equal(f.exists("bridge-error.json"), true);
        await f.emit("session_shutdown");
        continue;
    }
    const prepared = await f.emit("before_agent_start", { prompt: f.prompts[0], systemPrompt: ["native policy"] });
    assert.equal(prepared.systemPrompt[0], "native policy");
    await f.emit("agent_start");
    const call = { toolName: "task", toolCallId: "root-call", input: dispatchInput };
    if (scenario === "complete") {
        const genuine = f.roster.get(probeName);
        f.roster.set(probeName, { name: probeName, sourceInfo: { source: "extension", path: "foreign" } });
        assert.equal((await f.emit("tool_call", { toolName: probeName })).block, true);
        f.roster.set(probeName, genuine);
        assert.equal((await inspect(f, "read")).trackr_gate, "blocked");
        f.ctx.inspectFileApproval = () => ({ policy: "allow", reason: "native approval policy only" });
        const result = await inspect(f, "read", "child-owned.txt");
        assert.deepEqual([result.target_permission, result.trackr_gate], ["allow", "blocked"]);
        assert.equal((await f.emit("tool_call", { toolName: "read", input: { path: result.path } })).block, true,
            "a native policy readback cannot override configured-root execution restrictions");
        assert.equal((await inspect(f, "submit_goal_outcome")).trackr_gate, "blocked");
        assert.equal((await inspect(f, "wait")).trackr_gate, "blocked");
        const task = f.roster.get("task");
        f.roster.set("task", { name: "task", sourceInfo: { source: "extension", path: "foreign" } });
        assert.equal((await inspect(f, "task")).trackr_gate, "blocked");
        assert.equal((await f.emit("tool_call", call)).block, true);
        f.roster.set("task", task);
        assert.equal((await inspect(f, "task")).trackr_gate, "conditional");
        // Inspection must not reserve the child or authorize an unclaimed spawn.
        assert.equal((await f.emit("before_subagent_spawn", { agent: childPlan[0].agent, invocationKind: "task", spawnKey: "Check" })).block, true);
    }
    assert.equal((await f.emit("tool_call", { ...call, toolName: "eval" })).block, true);
    assert.equal((await f.emit("tool_call", { ...call, input: { ...dispatchInput, context: "different" } })).block, true);
    const wrong = structuredClone(dispatchInput);
    wrong.tasks[1].agent = "another-role";
    assert.equal((await f.emit("tool_call", { ...call, input: wrong })).block, true);
    if (scenario !== "root-only") {
        assert.equal(await f.emit("tool_call", call), undefined);
        if (scenario === "complete") assert.equal((await inspect(f, "task")).trackr_gate, "blocked");
        const spawn = { agent: childPlan[0].agent, invocationKind: "task", patterns: ["configured-role"], spawnKey: "Check-2" };
        assert.equal((await f.emit("before_subagent_spawn", { ...spawn, invocationKind: "eval" })).block, true);
        assert.equal((await f.emit("before_subagent_spawn", { ...spawn, agent: "task" })).block, true);
        assert.equal(await f.emit("before_subagent_spawn", spawn), undefined);
        assert.equal((await f.emit("before_subagent_spawn", spawn)).block, true);
        if (scenario === "complete") {
            const q = { tool: "read", path: "child-local.txt" };
            const child = childFixture(f, "Check-2", childPlan[0].agent);
            let decisions = 0;
            child.ctx.inspectFileApproval = () => { ++decisions; return { policy: "deny", reason: "child native deny" }; };
            await assert.rejects(probe(child, q), /enrolled/);
            await child.emit("session_start");
            assert.equal((await inspect(child, q.tool, q.path)).target_permission, "deny", "never borrow the root's allow");
            child.roster.delete("read");
            assert.equal((await inspect(child, q.tool, q.path)).target_permission, "unknown", "child registry only");
            await assert.rejects(probe(child, { tool: "read" }));
            const foreign = childFixture(f, "Check-3", childPlan[0].agent);
            await foreign.emit("session_start");
            await assert.rejects(probe(foreign, q), /admitted/);
            await foreign.emit("session_shutdown");
            f.control({ quotaPaused: true });
            await assert.rejects(probe(child, q), /unpaused/);
            f.control();
            f.prompts.push("manual turn");
            await assert.rejects(probe(child, q), /matching managed/);
            f.prompts.pop();
            await child.emit("session_shutdown");
            await assert.rejects(probe(child, q), /enrolled/);
            assert.equal(decisions, 1);
        }
        assert.equal((await f.emit("tool_call", { ...call, toolCallId: "replay" })).block, true);
        await f.emit("tool_execution_start", { toolCallId: call.toolCallId, toolName: "task", args: call.input });
        const results = structuredClone(singleResults);
        if (scenario === "partial") results.pop();
        if (scenario === "mismatch") results[0].assignment += " modified";
        if (scenario === "failed") results[0].exitCode = 1;
        if (scenario === "aborted") results[0].aborted = true;
        await f.emit("tool_execution_end", { toolName: "task", toolCallId: scenario === "wrong-call" ? "foreign-call" : call.toolCallId,
            result: { details: { results } }, isError: false });
    }
    if (scenario === "complete") {
        assert.equal((await inspect(f, "submit_goal_outcome")).trackr_gate, "conditional");
        assert.equal(await f.emit("tool_call", { toolName: "submit_goal_outcome", input: { ...goal, attempt_id: first } }), undefined);
        await submit(f, { ...goal, attempt_id: first });
    } else await assert.rejects(submit(f, { ...goal, attempt_id: first }));
    await f.emit("agent_end", completed);
    assert.equal(f.exists(`completion-${first}.json`), scenario === "complete", scenario);
    assert.equal(f.exists("bridge-error.json"), scenario !== "complete", scenario);
    if (scenario === "complete") assert.deepEqual(f.read(`completion-${first}.json`).configuredChildren,
        childPlan.map((child, i) => ({ name: child.name, id: singleResults[i].id, stepped: false })));
    await f.tick();
    assert.equal(f.prompts.length, 1, "never replay an ambiguous native assignment");
    await f.emit("session_shutdown");
}
// Native 18.22.1 may return a scheduling receipt before any child settles.
// Cover one-step/flat dispatch and the normal wait job shape; pending is never success.
for (const outcome of ["completed", "failed", "cancelled", "missing"]) {
    const f = fixture("detached-child-" + outcome);
    const child = childPlan[0], id = "Check-7";
    const input = { name: child.name, agent: child.agent, steps: [child.task], solutionSpace: "Follow the authored assignment" };
    const call = { toolName: "task", toolCallId: "spawn", input };
    const job = { id, type: "task", agentId: id, status: "running" };
    let running = [job];
    f.ctx.getAsyncJobSnapshot = () => ({ running, recent: [], delivery: { pendingJobIds: [], delivering: false } });
    await f.emit("session_start");
    f.write(f.command(first, { mode: "subagents", agents: [child], attemptId: first, goalReportRequired: outcome === "completed" }));
    await f.tick();
    await f.emit("before_agent_start", { prompt: f.prompts[0], systemPrompt: [] });
    await f.emit("agent_start");
    assert.equal(await f.emit("tool_call", call), undefined);
    await f.emit("tool_execution_start", { toolName: "task", toolCallId: call.toolCallId, args: input });
    await f.emit("tool_execution_end", { toolName: "task", toolCallId: call.toolCallId, isError: false, result: { details: {
        async: { state: "running", type: "task", jobId: id }, results: [],
        progress: [{ id, index: 0, agent: child.agent, assignment: `## Step 1\n${child.task}`, status: "pending" }],
    } } });
    if (outcome === "completed") assert.equal((await inspect(f, "wait")).trackr_gate, "conditional");
    await f.emit("agent_end", completed);
    await assert.rejects(probe(f, { tool: "wait" })); // The root already finalized its scheduling turn.
    await f.tick();
    assert.equal(f.exists(`completion-${first}.json`), false);
    const wait = { toolName: "wait", toolCallId: "wait", input: {} };
    assert.equal(await f.emit("tool_call", wait), undefined);
    await f.emit("tool_execution_end", { ...wait, isError: false, result: { details: {
        op: "wait", jobs: [{ type: "task", id: outcome === "missing" ? "Other" : id,
            agentUrlId: outcome === "missing" ? "Other" : id, status: outcome, resultText: "Actual output" }],
    } } });
    running = [];
    await f.tick();
    assert.equal(f.exists(`completion-${first}.json`), outcome === "completed");
    assert.equal(f.exists("bridge-error.json"), outcome !== "completed");
    await f.emit("session_shutdown");
}
const image = { type: "image", mimeType: "image/png", data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aG8sAAAAASUVORK5CYII=" };
const illustrated = fixture("image-delivery");
await illustrated.emit("session_start");
illustrated.write(illustrated.command(first, { images: [image] }));
await illustrated.tick();
assert.deepEqual(illustrated.prompts[0].slice(1), [image], "managed delivery must retain exact image bytes and MIME");
assert.equal(illustrated.prompts[0][0].type, "text");
await illustrated.emit("before_agent_start", { prompt: illustrated.prompts[0][0].text });
await illustrated.emit("agent_start");
await illustrated.emit("agent_end", completed);
assert.equal(illustrated.read(`completion-${first}.json`).message.content[0].text, "verified result");
await illustrated.tick();
assert.equal(illustrated.prompts.length, 1, "image commands must not replay");
const textOnly = fixture("image-unsupported-model", ["text"]);
await textOnly.emit("session_start");
textOnly.write(textOnly.command(first, { images: [image] }));
await textOnly.tick();
assert.deepEqual(textOnly.prompts, [], "unsupported models must not receive an image-stripped prompt");
assert.equal(textOnly.exists("bridge-error.json"), true);
const f = fixture("modal");
await f.emit("session_start");
const original = f.command(first);
f.write(original);
f.idle(false);
await f.tick();
assert.equal(f.prompts.length, 0, "active calls must not be steered");
f.idle(true);
f.pending(true);
await f.tick();
assert.equal(f.prompts.length, 0, "queued work must not be interrupted");
f.pending(false);
await f.tick();
await f.tick();
assert.equal(f.prompts.length, 1, "unacknowledged SDK delivery must not be retried");
assert.ok(f.prompts[0].endsWith(original.prompt));
assert.deepEqual(f.ui, { overlay: "Usage", draft: "keep this draft", history: ["previous turn"] });
assert.equal(f.aborts, 0);
assert.equal(f.shutdowns, 0);
assert.equal(f.exists(`started-${first}.json`), false, "sendUserMessage is not an acknowledgement");
await f.emit("before_agent_start", { prompt: "unrelated manual prompt" });
await f.emit("agent_start");
await f.emit("agent_end", completed);
assert.equal(f.exists(`started-${first}.json`), false);
assert.equal(f.exists(`completion-${first}.json`), false);
// The supported SDK expands mentions before this hook; the run marker survives.
await f.emit("before_agent_start", { prompt: f.prompts[0].replace("@task", "expanded agent instructions") });
await f.emit("agent_start");
assert.deepEqual(f.read(`started-${first}.json`), {
    runId: first, taskId, sessionId: "owned-session", pid: process.pid,
    model: "provider/model", started: true,
});
assert.equal((await f.emit("tool_call", { toolName: "ask" })).block, true);
await f.emit("tool_execution_start", { toolName: "task", args: { tasks: [{ name: "TodoItem0001" }] } });
await f.emit("agent_end", { ...completed, willContinue: true });
await f.emit("agent_start");
f.pending(true);
await f.emit("agent_end", completed);
assert.equal(f.exists(`completion-${first}.json`), false, "continuations are not final completions");
f.pending(false);
await f.emit("agent_end", completed);
assert.deepEqual(f.read(`completion-${first}.json`).subtasks, ["TodoItem0001"]);
assert.equal(f.read(`completion-${first}.json`).message.content[0].text, "verified result");
await f.tick();
assert.equal(f.prompts.length, 1, "completed command must not redispatch");

f.write(f.command(second, { mode: "loop", allowHumanInput: true }));
await f.tick();
await f.emit("before_agent_start", { prompt: f.prompts[1] });
await f.emit("agent_start");
assert.equal(await f.emit("tool_call", { toolName: "ask" }), undefined, "checkpoint must remain interactive");
await assert.rejects(submit(f, { ...goal, attempt_id: second }));
await f.tools.get("submit_loop_status").execute("tool", { outcome: "complete", evidence: "checked" }, f.signal, undefined, f.ctx);
await f.emit("agent_end", completed);
assert.deepEqual(f.read(`completion-${second}.json`).loopStatus, { outcome: "complete", evidence: "checked" });
f.write(original);
await f.tick();
assert.equal(f.prompts.length, 2, "an older completed run must not be accepted after another run");

for (const [a, b] of [["continue", "complete"], ["complete", "continue"]]) {
    const duplicate = fixture(`duplicate-loop-${a}`);
    await duplicate.emit("session_start");
    duplicate.write(duplicate.command(first, { mode: "loop" }));
    await duplicate.tick();
    await duplicate.emit("before_agent_start", { prompt: duplicate.prompts[0] });
    await duplicate.emit("agent_start");
    const report = duplicate.tools.get("submit_loop_status");
    await report.execute("first", { outcome: a, evidence: "first report" }, duplicate.signal, undefined, duplicate.ctx);
    await assert.rejects(
        report.execute("second", { outcome: b, evidence: "second report" }, duplicate.signal, undefined, duplicate.ctx),
        /already submitted a status/,
    );
    await duplicate.emit("agent_end", completed);
    await duplicate.tick();
    assert.equal(duplicate.exists(`completion-${first}.json`), false);
    assert.equal(duplicate.prompts.length, 1);
    await duplicate.emit("session_shutdown");
}

const lost = fixture("lost");
await lost.emit("session_start");
lost.write(lost.command(first));
await lost.tick();
await lost.tick();
await lost.emit("agent_end", completed);
assert.equal(lost.prompts.length, 1);
assert.equal(lost.exists(`started-${first}.json`), false);
assert.equal(lost.exists(`completion-${first}.json`), false, "idle/end without accepted prompt is not success");

for (const [name, changes] of [
    ["expired", { expiresAt: 0 }],
    ["wrong-session", { sessionId: "other-session" }],
    ["wrong-process", { pid: process.pid + 1 }],
    ["wrong-model", { model: "provider/other" }],
]) {
    const rejected = fixture(name);
    await rejected.emit("session_start");
    rejected.write(rejected.command(first, changes));
    await rejected.tick();
    await rejected.tick();
    assert.equal(rejected.prompts.length, 0);
    assert.equal(typeof rejected.read("bridge-error.json").error, "string");
}

const invalid = fixture("invalid-command");
await invalid.emit("session_start");
writeFileSync(join(invalid.directory, "command.json"), "{");
await invalid.tick();
invalid.write(invalid.command(first));
await invalid.tick();
assert.equal(invalid.prompts.length, 0, "a command parse failure must fail closed, not retry forever");
assert.ok(invalid.exists("bridge-error.json"));

const brokenAck = fixture("broken-ack");
await brokenAck.emit("session_start");
brokenAck.write(brokenAck.command(first));
await brokenAck.tick();
mkdirSync(join(brokenAck.directory, `started-${first}.json.tmp`));
await brokenAck.emit("before_agent_start", { prompt: brokenAck.prompts[0] });
await brokenAck.emit("agent_start");
await brokenAck.tick();
await brokenAck.emit("agent_start");
await brokenAck.emit("agent_end", completed);
assert.equal(brokenAck.prompts.length, 1);
assert.ok(brokenAck.exists("bridge-error.json"));
assert.equal(brokenAck.exists(`started-${first}.json`), false);
assert.equal(brokenAck.exists(`completion-${first}.json`), false, "failed acknowledgement cannot report completion");

async function start(f, control = {}) {
    await f.emit("session_start");
    f.write(f.command(first));
    f.control(control);
    await f.tick();
    await f.emit("before_agent_start", { prompt: f.prompts[0] });
    await f.emit("agent_start");
    f.idle(false);
}

async function flushWaiters() {
    for (let i = 0; i < 8; i++) await Promise.resolve();
}

// Exercise the production Unix socket and SO_PEERCRED admission (not a
// receipt-file imitation). Only the SDK session/provenance getters are simulated.
{
    const stat = readFileSync("/proc/self/stat", "utf8");
    const start_ticks = stat.slice(stat.lastIndexOf(")") + 2).split(" ")[19];
    const ids = { projectId: crypto.randomUUID(), attemptId: crypto.randomUUID(), runtimeId: crypto.randomUUID(),
        occupancyId: crypto.randomUUID(), agentId: crypto.randomUUID() };
    let busy = false, idleChecks = 0;
    const w = fixture("watch", undefined, undefined, true, {
        config: { backendPid: process.pid, backendStartTicks: start_ticks },
        open(scope, entries) {
            assert.equal(scope.attempt, ids.attemptId);
            assert.equal(scope.owner.agent_id, ids.agentId);
            assert.equal(entries, false);
            if (busy) throw Error("busy"); // Includes native compaction/post-prompt work.
            idleChecks++;
            return { valid: () => !busy };
        },
    });
    let jobs = { running: [], delivery: { delivering: false, pendingJobIds: [] } };
    w.ctx.getAsyncJobSnapshot = () => jobs;
    await w.emit("session_start");
    const ready = w.read("ready.json");
    assert.equal(ready.watchCapability, "trackr.watch/1");
    w.write(w.command(first, { ...ids, goalReportRequired: true }));
    await w.tick();
    await w.emit("before_agent_start", { prompt: w.prompts[0], systemPrompt: [] });
    await w.emit("agent_start");
    unlinkSync(join(w.directory, "command.json"));
    const rpc = async (op, extra = {}) => {
        const req = { v: ready.watchCapability, nonce: crypto.randomUUID(), run: first, project: ids.projectId,
            runtime: ids.runtimeId, attempt: ids.attemptId, occupancy: ids.occupancyId, task: taskId,
            session: ready.sessionId, instance: ready.questionInstanceId, pid: process.pid, start_ticks, op, ...extra };
        const socket = createConnection(join(w.directory, "watch.sock"));
        const response = new Promise((resolve, reject) => {
            let data = "";
            socket.on("error", reject).on("data", b => data += b).once("end", () => {
                try { resolve(JSON.parse(data)); } catch (e) { reject(e); }
            });
            socket.once("connect", () => socket.write(JSON.stringify(req) + "\n"));
        });
        const timer = setInterval(() => w.tick(), 5);
        try {
            const result = await promptly(response);
            assert.equal(result.nonce, req.nonce);
            return result;
        } finally { clearInterval(timer); socket.destroy(); }
    };
    const stop = (sample, extra = {}) => rpc("stop", { sequence: sample.sequence, tool_seen: sample.tool_seen,
        deadline_ms: Date.now() + 2000, ...extra });
    const sample = await rpc("sample");
    assert.deepEqual(sample.actions, ["started"]);
    assert.equal(sample.phase, "stranded");
    assert.equal((await rpc("sample")).sequence, sample.sequence, "polling alone is not progress");
    for (const key of ["run", "attempt", "occupancy", "runtime", "instance", "start_ticks"]) {
        assert.equal((await stop(sample, { [key]: "changed" })).status, "changed");
    }
    w.pending(true);
    assert.equal((await stop(sample)).status, "refused");
    w.pending(false);
    jobs.running.push({ id: "native-child" });
    assert.equal((await rpc("sample")).phase, "wait");
    jobs.running.length = 0;
    jobs.delivery.pendingJobIds.push("awaiting-delivery");
    assert.equal((await stop(sample)).status, "refused");
    jobs.delivery.pendingJobIds.length = 0;
    busy = true;
    assert.equal((await stop(sample)).status, "refused");
    busy = false;
    await inspect(w, "read");
    await w.emit("tool_execution_start", { toolName: probeName, toolCallId: "probe" });
    const probing = await rpc("sample");
    assert.equal(probing.phase, "tool");
    assert.equal(probing.tool_seen, true, "other native tool hooks cannot be certified side-effect free");
    await w.emit("tool_execution_end", { toolName: probeName, toolCallId: "probe" });
    assert.equal((await rpc("sample")).tool_seen, true);
    await w.emit("before_provider_request");
    assert.equal((await rpc("sample")).phase, "model");
    assert.equal((await stop(sample)).status, "refused");
    await w.emit("message_end", { message: completed.messages[0] });
    await w.emit("tool_execution_start", { toolName: "private-name", toolCallId: "private-id" });
    const tool = await rpc("sample");
    assert.equal(tool.phase, "tool");
    assert.ok(tool.tool_seen);
    assert.equal((await rpc("sample")).sequence, tool.sequence);
    await w.emit("tool_execution_end", { toolName: "private-name", toolCallId: "private-id" });
    const after = await rpc("sample");
    assert.deepEqual(after.actions, ["started","tool_started","tool_finished","model_started","model_finished","tool_started","tool_finished"]);
    assert.equal((await stop(sample)).status, "refused", "a late action invalidates old authority");
    w.control({ dispatchPaused: true });
    assert.equal((await stop(after)).status, "refused");
    w.control(); await w.tick();
    const receipt = join(w.directory, `completion-${first}.json`);
    writeFileSync(receipt, "{}"); // Even unknown terminal evidence precludes retirement.
    assert.equal((await stop(after)).status, "terminal");
    unlinkSync(receipt);
    const before = idleChecks;
    assert.equal((await stop(after)).status, "accepted");
    assert.ok(idleChecks >= before + 2);
    assert.equal((await rpc("readback", { sequence: after.sequence })).status, "retired");
    assert.equal((await stop(after)).status, "changed", "no second retirement");
    await w.emit("agent_end", completed);
    assert.equal(w.exists(`completion-${first}.json`), false);
    assert.equal(w.aborts, 0);
    assert.equal(w.shutdowns, 0);
    assert.equal(w.prompts.length, 1);
    await w.emit("session_shutdown");
}

const realNow = Date.now;
let now = realNow();
Date.now = () => now;
try {
    const held = fixture("native-hold");
    await start(held, { quotaPaused: true });
    const operations = [];
    const rootWait = nextOperation(held.gate, held.signal, operations, "root model");
    const childWait = nextOperation(held.gate, held.signal, operations, "child tool");
    await flushWaiters();
    assert.deepEqual(operations, [], "root and in-process child boundaries must share the hold");
    assert.ok(held.exists(`started-${first}.json`), "native hold must not block dispatch acknowledgement");
    now += 31_000;
    held.control({ quotaPaused: true });
    await held.tick();
    await flushWaiters();
    assert.deepEqual(operations, [], "a native hold must outlive timed extension request callbacks");
    assert.equal(held.aborts, 0, "quota suspension must not cancel the existing turn");
    held.gate.resume();
    await flushWaiters();
    assert.deepEqual(operations, [], "native UI resume must not release Trackr quota waiters");
    held.control({ dispatchPaused: true });
    await held.tick();
    await flushWaiters();
    assert.deepEqual(operations, [], "quota reset must not override Trackr manual Pause");
    held.control();
    await held.tick();
    await promptly(Promise.all([rootWait, childWait]));
    assert.deepEqual(operations, ["root model", "child tool"]);
    assert.equal(held.prompts.length, 1, "reset must continue the existing turn, never replay its prompt");

    held.control({ quotaPaused: true });
    await held.tick();
    const completionWait = held.gate.waitUntilResumed();
    await held.emit("agent_end", completed);
    await promptly(completionWait);
    assert.ok(held.exists(`completion-${first}.json`), "a hold must not block a draining terminal completion");
    await held.tick();
    assert.equal(held.prompts.length, 1);
    held.idle(true);
    held.write(held.command(second));
    await held.tick();
    await held.emit("before_agent_start", { prompt: held.prompts[1] });
    await held.emit("agent_start");
    const afterCompletion = [];
    await promptly(nextOperation(held.gate, held.signal, afterCompletion, "next task"));
    assert.deepEqual(afterCompletion, ["next task"], "a completed run's hold must not leak into the next task");

    const manual = fixture("native-manual");
    manual.gate.pause();
    await start(manual, { quotaPaused: true });
    const manualOperations = [];
    const manualWait = nextOperation(manual.gate, manual.signal, manualOperations, "manual resume");
    manual.control();
    await manual.tick();
    await manual.emit("agent_end", completed);
    await flushWaiters();
    assert.deepEqual(manualOperations, [], "quota reset and completion must preserve a preexisting native pause");
    manual.gate.resume();
    await promptly(manualWait);
    assert.deepEqual(manualOperations, ["manual resume"]);

    const lease = fixture("expired-lease");
    await start(lease);
    now += 5001;
    await lease.tick();
    const leaseOperations = [];
    const leaseWait = nextOperation(lease.gate, lease.signal, leaseOperations, "renewed lease");
    await flushWaiters();
    assert.deepEqual(leaseOperations, [], "an expired backend lease must close active native boundaries");
    unlinkSync(join(lease.directory, "pause.json"));
    await lease.tick();
    await flushWaiters();
    assert.deepEqual(leaseOperations, [], "a missing lease cannot reopen an active turn");
    lease.control();
    await lease.tick();
    await promptly(leaseWait);
    assert.deepEqual(leaseOperations, ["renewed lease"], "a fresh control must resume the same blocked turn");
    assert.equal(lease.prompts.length, 1);

    const absent = fixture("absent-initial-lease");
    await absent.emit("session_start");
    absent.write(absent.command(first));
    unlinkSync(join(absent.directory, "pause.json"));
    await absent.tick();
    await absent.emit("before_agent_start", { prompt: absent.prompts[0] });
    await absent.emit("agent_start");
    const absentOperations = [];
    const absentWait = nextOperation(absent.gate, absent.signal, absentOperations, "first model");
    await flushWaiters();
    assert.deepEqual(absentOperations, [], "initial SDK delivery is not permission to spend without a lease");
    absent.control();
    await absent.tick();
    await promptly(absentWait);
    assert.deepEqual(absentOperations, ["first model"]);

    for (const [name, invalidControl] of [
        ["malformed", "{"],
        ["mismatched", { runId: second }],
        ["invalid-flags", { quotaPaused: "false" }],
    ]) {
        const bad = fixture(`invalid-pause-${name}`);
        await start(bad);
        if (typeof invalidControl === "string") {
            writeFileSync(join(bad.directory, "pause.json"), invalidControl);
        } else {
            bad.control(invalidControl);
        }
        await bad.tick();
        const badOperations = [];
        const badWait = nextOperation(bad.gate, bad.signal, badOperations, "forbidden late call");
        bad.control();
        await bad.tick();
        await flushWaiters();
        assert.deepEqual(badOperations, [], "invalid protocol must fail closed, not retry a repaired command");
        assert.ok(bad.exists("bridge-error.json"));
        writeFileSync(join(bad.directory, "stop"), "");
        await bad.tick();
        await promptly(badWait);
        bad.gate.resume();
        await bad.tick();
        assert.deepEqual(badOperations, [], "stop must cancel native waiters without a late model/tool call");
        assert.equal(bad.aborts, 1);
        assert.equal(bad.shutdowns, 1);
        assert.equal(bad.gate.paused, true, "the gate must remain closed during shutdown");
        assert.equal(bad.exists(`completion-${first}.json`), false);
    }

    const stopped = fixture("stop-held-turn");
    await start(stopped, { quotaPaused: true });
    const stoppedOperations = [];
    const stoppedWait = nextOperation(stopped.gate, stopped.signal, stoppedOperations, "late tool");
    writeFileSync(join(stopped.directory, "stop"), "");
    await stopped.tick();
    await promptly(stoppedWait);
    assert.deepEqual(stoppedOperations, [], "stop must remain responsive under an ordinary quota hold");
    assert.equal(stopped.aborts, 1);

    const reloaded = fixture("reload-held-root");
    await start(reloaded, { quotaPaused: true });
    await reloaded.emit("session_shutdown", {}, { ...reloaded.ctx, hasUI: false });
    assert.equal(reloaded.gate.paused, true, "headless child shutdown must not release the root's hold");
    await reloaded.emit("session_shutdown");
    assert.equal(reloaded.gate.paused, false, "unloading the owning bridge must release its native pause");
    const replacement = fixture("reload-replacement", ["text", "image"], reloaded.gate, false);
    await start(replacement);
    replacement.gate.pause();
    replacement.gate.resume();
    assert.equal(replacement.gate.paused, false, "an unloaded bridge must not reacquire a stale hold");
    const reloadOperations = [];
    await promptly(nextOperation(replacement.gate, replacement.signal, reloadOperations, "replacement tool"));
    assert.deepEqual(reloadOperations, ["replacement tool"]);
    await replacement.emit("session_shutdown");

    const manualPause = fixture("reload-manual-pause");
    manualPause.gate.pause();
    await manualPause.emit("session_start");
    await manualPause.emit("session_shutdown");
    assert.equal(manualPause.gate.paused, true, "unload must preserve a native pause the bridge does not own");
    manualPause.gate.resume();
    assert.equal(stopped.shutdowns, 1);
} finally {
    Date.now = realNow;
}
"#,
    )
    .unwrap();
    // The installed OMP executable embeds Bun; no separate JS runtime is needed.
    let output = Command::new("omp")
        .env("BUN_BE_BUN", "1")
        .env_remove("HERDR_PANE_ID")
        .arg(&harness)
        .arg(directory.path())
        .output()
        .expect("The installed OMP/Bun runtime is required for the extension contract");
    assert!(
        output.status.success(),
        "OMP bridge contract failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn afk_question_policy_preserves_answers_and_bounds_continuation() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("questions.ts"),
        include_str!("../assets/omp_questions.ts"),
    )
    .unwrap();
    let harness = directory.path().join("questions-contract.js");
    std::fs::write(&harness, include_str!("omp_questions_contract.js")).unwrap();
    let output = Command::new("omp")
        .env("BUN_BE_BUN", "1")
        .arg(&harness)
        .output()
        .expect("The installed OMP/Bun runtime is required for the question contract");
    assert!(
        output.status.success(),
        "OMP AFK question contract failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn native_todo_transport_preserves_order_and_fences_session_switches() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("todos.ts"),
        include_str!("../assets/omp_todos.ts"),
    )
    .unwrap();
    let harness = directory.path().join("todos-contract.js");
    std::fs::write(&harness, include_str!("omp_todos_contract.js")).unwrap();
    let output = Command::new("omp")
        .env("BUN_BE_BUN", "1")
        .arg(&harness)
        .output()
        .expect("The installed OMP/Bun runtime is required for the todo contract");
    assert!(
        output.status.success(),
        "OMP todo transport contract failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn configured_todo_execution_runs_root_and_exact_children_without_early_completion() {
    let directory = tempfile::tempdir().unwrap();
    for (name, source) in [
        ("bridge.ts", include_str!("../assets/omp_bridge.ts")),
        ("context.ts", include_str!("../assets/omp_context.ts")),
        ("questions.ts", include_str!("../assets/omp_questions.ts")),
        ("todos.ts", include_str!("../assets/omp_todos.ts")),
        ("screenshots.ts", include_str!("../assets/omp_screenshots.ts")),
    ] {
        std::fs::write(directory.path().join(name), source).unwrap();
    }
    let harness = directory.path().join("todo-execution-contract.js");
    std::fs::write(&harness, include_str!("omp_todo_execution_contract.js")).unwrap();
    let output = Command::new("omp")
        .env("BUN_BE_BUN", "1")
        .env_remove("HERDR_PANE_ID")
        .arg(&harness)
        .arg(directory.path())
        .output()
        .expect("The installed OMP/Bun runtime is required for the configured todo contract");
    assert!(
        output.status.success(),
        "OMP configured todo execution contract failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
