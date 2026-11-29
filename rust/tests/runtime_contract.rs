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
    fn ready(&self) -> herdr_trackr::queue::CloseFuture {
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
        );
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

#[test]
fn engine_lane_backend_death_drains_detached_workflow_before_database_reopen() {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    // Not in the backend or guard's process tree.
    let mut unrelated = Process(Command::new("/bin/sleep").arg("20").spawn().unwrap());
    let mut backend = Backend::new_with_fixture(false);
    let project = backend.project_id();
    let client = Client::builder().timeout(Duration::from_secs(5)).build().unwrap();
    let marker = backend.directory.path().join("command-pids");
    let script = r#"
import json, os, sys, time
from pathlib import Path
json.load(sys.stdin)
guard = os.getppid()
if os.fork() == 0:
    os.setsid()
    p = Path(sys.argv[1])
    tmp = p.with_suffix('.tmp')
    tmp.write_text(f'{guard} {os.getppid()} {os.getpid()}')
    tmp.rename(p)
    time.sleep(15)
    os._exit(0)
os.wait()
"#;
    let origin = backend.url.clone();
    let url = |path: &str| format!("{origin}/api/{path}?project_id={project}");
    let post = |path: &str, body: Value| -> Value {
        client.post(url(path)).json(&body).send().unwrap().error_for_status().unwrap().json().unwrap()
    };
    let flow = post("workflows", json!({
        "name":"Command custody fixture",
        "nodes":[{"id":"command","title":"Command","operation":{
            "type":"command","program":"/usr/bin/python3",
            "args":["-c",script,marker],"timeout_seconds":10
        },"metadata":{}}],
        "edges":[],"loops":[],"max_steps":1,"time_limit_seconds":30,"metadata":{}
    }));
    let run = post(&format!("workflows/{}/runs", flow["id"].as_str().unwrap()), json!({"inputs":{}}));
    let path = format!("workflow-runs/{}", run["id"].as_str().unwrap());
    post(&format!("{path}/control"), json!({"action":"step"}));

    let deadline = Instant::now() + Duration::from_secs(5);
    let marker_text = loop {
        if let Ok(value) = std::fs::read_to_string(&marker) {
            break value;
        }
        assert!(Instant::now() < deadline, "detached command child did not start");
        thread::sleep(Duration::from_millis(10));
    };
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
    assert!(!escaped, "command processes survived backend death");
    assert!(unrelated.0.try_wait().unwrap().is_none());
    let deadline = Instant::now() + Duration::from_secs(5);
    while lock() != 0 {
        assert!(Instant::now() < deadline, "command guard did not release ownership");
        thread::sleep(Duration::from_millis(10));
    }
    drop(db);
    backend.process = Backend::spawn(&backend.directory, &backend.address, &backend.native, false);
    backend.ready();
    let readback: Value = client.get(url(&path)).send().unwrap().error_for_status().unwrap().json().unwrap();
    assert_eq!(readback["status"], "interrupted");
    assert_eq!(readback["attempts"].as_array().unwrap().len(), 1);
    assert_eq!(readback["attempts"][0]["status"], "interrupted");
    let resume = client.post(url(&format!("{path}/control"))).json(&json!({"action":"resume"})).send().unwrap();
    assert_eq!(resume.status().as_u16(), 409);
    assert_eq!(std::fs::read_to_string(marker).unwrap(), marker_text);
}

#[test]
fn owner_lane_hard_completion_fault_exits_nonzero_and_reopens_as_unknown() {
    let mut backend = Backend::new_with_fixture(false);
    let project = backend.project_id();
    let client = Client::builder().timeout(Duration::from_secs(5)).build().unwrap();
    let marker = backend.directory.path().join("exact-effect");
    let origin = backend.url.clone();
    let url = |path: &str| format!("{origin}/api/{path}?project_id={project}");
    let get = |path: &str| -> Value {
        client.get(url(path)).send().unwrap().error_for_status().unwrap().json().unwrap()
    };
    let post = |path: &str, body: Value| -> Value {
        client.post(url(path)).json(&body).send().unwrap().error_for_status().unwrap().json().unwrap()
    };
    let flow = post("workflows", json!({
        "name":"Hard finish fault",
        "nodes":[{"id":"command","title":"One effect","operation":{
            "type":"command","program":"/bin/sh","args":["-c",
                "cat >/dev/null; printf 'once\\n' >> \"$1\"; printf '%s\\n' '{\"original\":true}'",
                "--",marker],"timeout_seconds":10
        },"metadata":{}}],
        "edges":[],"loops":[],"max_steps":1,"time_limit_seconds":30,"metadata":{}
    }));
    let run = post(&format!("workflows/{}/runs", flow["id"].as_str().unwrap()), json!({"inputs":{}}));
    let path = format!("workflow-runs/{}", run["id"].as_str().unwrap());
    let db = rusqlite::Connection::open(backend.directory.path().join("tasks.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fixture_refuses_terminal BEFORE UPDATE ON workflow_runs
         WHEN json_extract(NEW.snapshot,'$.attempts[0].status')='succeeded'
         BEGIN SELECT RAISE(ABORT,'synthetic terminal write refusal'); END;"
    ).unwrap();
    post(&format!("{path}/control"), json!({"action":"step"}));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let queue = get("queue");
        if queue["error"].as_str().is_some_and(|message| message.contains("synthetic terminal write refusal")) {
            assert_eq!(queue["playing"], false);
            break;
        }
        assert!(Instant::now() < deadline, "{queue}");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "once\n");
    let before = get(&path);
    let attempt = before["attempts"][0]["id"].clone();
    assert_eq!(before["attempts"][0]["status"], "running");
    assert!(before["attempts"][0]["output"].is_null());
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
    let reopened = get(&path);
    assert_eq!(reopened["status"], "interrupted");
    assert_eq!(reopened["attempts"].as_array().unwrap().len(), 1);
    assert_eq!(reopened["attempts"][0]["id"], attempt);
    assert_eq!(reopened["attempts"][0]["status"], "interrupted");
    assert!(reopened["attempts"][0]["output"].is_null());
    let resume = client.post(url(&format!("{path}/control"))).json(&json!({"action":"resume"})).send().unwrap();
    assert_eq!(resume.status().as_u16(), 409);
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "once\n");
    eprintln!("SIGTERM exit={exit}, same attempt={attempt}, reopened interrupted, effect count=1");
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

#[test]
fn maintenance_hold_is_owned_global_and_durable_across_http_and_mcp() {
    let mut backend = Backend::new();
    let client = Client::builder()
        .timeout(Duration::from_secs(5))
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
    let mut mcp = Process(
        Command::new(env!("CARGO_BIN_EXE_herdr-trackr-mcp"))
            .env("TASK_TRACKER_API_URL", &backend.url)
            .env("TASK_TRACKER_PROJECT_ID", Uuid::new_v4().to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let mut output = BufReader::new(mcp.0.stdout.take().unwrap());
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
        .build()
        .unwrap();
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
    let initialized = rpc(
        &mut mcp,
        &mut output,
        1,
        "initialize",
        json!({"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"regression","version":"1"}}),
    );
    assert!(initialized["capabilities"].get("tools").is_some());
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
fn managed_bridge_dispatch_is_modal_independent_and_never_replays_a_run() {
    let directory = tempfile::tempdir().unwrap();
    let bridge = directory.path().join("bridge.ts");
    std::fs::write(&bridge, include_str!("../assets/omp_bridge.ts")).unwrap();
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
function fixture(name, input = ["text", "image"], pauseGate = gate(), freshProcess = true) {
    if (freshProcess) {
        delete globalThis[Symbol.for("herdr-trackr.questions.v2")];
        delete globalThis[Symbol.for("herdr-trackr.todos.v2")];
        delete globalThis[Symbol.for("herdr-trackr.screenshots.v2")];
    }
    const directory = join(root, name);
    mkdirSync(directory);
    const handlers = new Map();
    const tools = new Map();
    const prompts = [];
    const timers = new Set();
    let activeTools = ["ask", "task", "wait"];
    let idle = true;
    let pending = false;
    const abort = new AbortController();
    let aborts = 0;
    let shutdowns = 0;
    const ui = { overlay: "Usage", draft: "keep this draft", history: ["previous turn"] };
    const ctx = {
        hasUI: true,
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
        registerTool: tool => tools.set(tool.name, tool),
        getActiveTools: () => activeTools,
        getAllTools: () => ["task","wait"].map(name => ({ name, sourceInfo: { source: "builtin", path: `<builtin:${name}>` } })),
        setActiveTools: async value => { activeTools = value; },
        setHumanInteractionPolicy: () => {},
        sendUserMessage: prompt => { prompts.push(prompt); },
    }, { directory, apiUrl: "http://127.0.0.1:1" }, pauseGate);
    const emit = async (name, event = {}, context = ctx) => {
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
        directory, prompts, tools, ui, ctx, emit, command, control, gate: pauseGate, signal: abort.signal,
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
    f.write(f.command(first, { mode: "subagents", agents: childPlan }));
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
    assert.equal((await f.emit("tool_call", { ...call, toolName: "eval" })).block, true);
    assert.equal((await f.emit("tool_call", { ...call, input: { ...dispatchInput, context: "different" } })).block, true);
    const wrong = structuredClone(dispatchInput);
    wrong.tasks[1].agent = "another-role";
    assert.equal((await f.emit("tool_call", { ...call, input: wrong })).block, true);
    if (scenario !== "root-only") {
        assert.equal(await f.emit("tool_call", call), undefined);
        const spawn = { agent: childPlan[0].agent, invocationKind: "task", patterns: ["configured-role"], spawnKey: "Check-2" };
        assert.equal((await f.emit("before_subagent_spawn", { ...spawn, invocationKind: "eval" })).block, true);
        assert.equal((await f.emit("before_subagent_spawn", { ...spawn, agent: "task" })).block, true);
        assert.equal(await f.emit("before_subagent_spawn", spawn), undefined);
        assert.equal((await f.emit("before_subagent_spawn", spawn)).block, true);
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
    f.write(f.command(first, { mode: "subagents", agents: [child] }));
    await f.tick();
    await f.emit("before_agent_start", { prompt: f.prompts[0], systemPrompt: [] });
    await f.emit("agent_start");
    assert.equal(await f.emit("tool_call", call), undefined);
    await f.emit("tool_execution_start", { toolName: "task", toolCallId: call.toolCallId, args: input });
    await f.emit("tool_execution_end", { toolName: "task", toolCallId: call.toolCallId, isError: false, result: { details: {
        async: { state: "running", type: "task", jobId: id }, results: [],
        progress: [{ id, index: 0, agent: child.agent, assignment: `## Step 1\n${child.task}`, status: "pending" }],
    } } });
    await f.emit("agent_end", completed);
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
