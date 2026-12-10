use std::{
    env,
    error::Error,
    ffi::OsString,
    fmt, fs,
    io::{self, BufWriter, Read, Write},
    net::IpAddr,
    time::Duration,
};

use anyhow::{Context, ensure};
use reqwest::{Method, StatusCode, blocking::Client};
use serde_json::Value;

pub const API_URL_ENV: &str = "TASK_TRACKER_API_URL";
pub const PROJECT_ID_ENV: &str = "TASK_TRACKER_PROJECT_ID";
pub const DEFAULT_API_URL: &str = "http://127.0.0.1:8000";

/// Exact public task admission spellings; deliberately no kebab-case aliases.
#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum TaskTriggerArgument {
    Fifo,
    #[value(name = "fifo_entry_connection_only_exit")]
    FifoEntryConnectionOnlyExit,
    #[value(name = "connection_only_entry_fifo_exit")]
    ConnectionOnlyEntryFifoExit,
    #[value(name = "connection_only")]
    ConnectionOnly,
}

impl From<TaskTriggerArgument> for herdr_trackr::types::TaskTriggerMode {
    fn from(value: TaskTriggerArgument) -> Self {
        match value {
            TaskTriggerArgument::Fifo => Self::Fifo,
            TaskTriggerArgument::FifoEntryConnectionOnlyExit => Self::FifoEntryConnectionOnlyExit,
            TaskTriggerArgument::ConnectionOnlyEntryFifoExit => Self::ConnectionOnlyEntryFifoExit,
            TaskTriggerArgument::ConnectionOnly => Self::ConnectionOnly,
        }
    }
}

const ORDINARY_TIMEOUT: Duration = Duration::from_secs(5);
const HIERARCHY_TIMEOUT: Duration = Duration::from_secs(60);
const AGENT_LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(120);
const ORCHESTRATION_TIMEOUT: Duration = Duration::from_secs(30 * 60);

fn uuid_shaped(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

/// Validates a resource identifier before interpolating it into an API path.
pub fn parse_id(value: &str) -> Result<String, String> {
    if uuid_shaped(value) {
        Ok(value.to_owned())
    } else {
        Err("ID must be a UUID in 8-4-4-4-12 form".into())
    }
}

/// Uninterpreted API origin setting. Each transport must validate it before use.
pub fn configured_api_url() -> anyhow::Result<String> {
    match env::var(API_URL_ENV) {
        Ok(value) => Ok(value),
        Err(env::VarError::NotPresent) => Ok(DEFAULT_API_URL.to_owned()),
        Err(env::VarError::NotUnicode(_)) => anyhow::bail!("{API_URL_ENV} must be valid UTF-8"),
    }
}

/// A synchronous client for Trackr's local JSON API.
#[derive(Debug, Clone)]
pub struct ApiClient {
    client: Client,
    base_url: String,
    // A bad environment pin must fail scoped requests, not global operations or explicit overrides.
    project_id: Option<OsString>,
}

impl ApiClient {
    /// Builds a client from `TASK_TRACKER_API_URL`, or the local default when it is unset.
    pub fn from_env() -> anyhow::Result<Self> {
        let mut client = Self::global_from_env()?;
        client.project_id = env::var_os(PROJECT_ID_ENV);
        Ok(client)
    }

    /// Builds a global client without reading or attaching `TASK_TRACKER_PROJECT_ID`.
    pub fn global_from_env() -> anyhow::Result<Self> {
        Self::new(&configured_api_url()?)
    }

    /// Builds a client for a loopback-only HTTP origin.
    pub fn new(api_url: &str) -> anyhow::Result<Self> {
        let base_url = normalize_api_url(api_url)?;
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .build()
            .context("Could not create the Trackr API client")?;
        Ok(Self {
            client,
            base_url,
            project_id: None,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Overrides the configured project for project-owned requests only.
    pub fn with_project_id(mut self, project_id: &str) -> anyhow::Result<Self> {
        self.project_id = Some(parse_id(project_id).map_err(anyhow::Error::msg)?.into());
        Ok(self)
    }

    pub fn get(&self, path: &str) -> ApiResult<Value> {
        self.request(Method::GET, path, None)
    }

    pub fn post(&self, path: &str, body: &Value) -> ApiResult<Value> {
        self.request(Method::POST, path, Some(body))
    }

    pub fn put(&self, path: &str, body: &Value) -> ApiResult<Value> {
        self.request(Method::PUT, path, Some(body))
    }
    pub fn patch(&self, path: &str, body: &Value) -> ApiResult<Value> {
        self.request(Method::PATCH, path, Some(body))
    }

    pub fn delete(&self, path: &str) -> ApiResult<Value> {
        self.request(Method::DELETE, path, None)
    }

    /// Deletes a resource with an explicit guarded JSON request body.
    pub fn delete_json(&self, path: &str, body: &Value) -> ApiResult<Value> {
        self.request(Method::DELETE, path, Some(body))
    }

    /// Read plain-text goals without inheriting the current project pin.
    pub fn get_project_goals(&self, id: uuid::Uuid) -> ApiResult<Value> {
        self.get(&format!("/api/projects/{id}/goals"))
    }

    /// Read the explicit workspace's revision-bound Rewrite or Auto-fill decision.
    pub fn get_project_goals_review(&self, id: uuid::Uuid) -> ApiResult<Value> {
        self.get(&format!("/api/projects/{id}/goals/review"))
    }

    /// Save only against the goals revision observed for this explicit project.
    pub fn set_project_goals(&self, id: uuid::Uuid, update: herdr_trackr::types::UpdateProjectGoals) -> ApiResult<Value> {
        herdr_trackr::types::validate_project_goals(&update.goals)
            .map_err(|error| ApiError::new(error.to_string()))?;
        self.put(&format!("/api/projects/{id}/goals"), &serde_json::json!(update))
    }

    /// Read backend-wide presence without attaching a project selector.
    pub fn get_user_presence(&self) -> ApiResult<Value> {
        self.get("/api/presence")
    }

    /// Persist backend-wide presence; this does not change Play/Pause intent.
    pub fn set_user_presence(
        &self,
        presence: herdr_trackr::types::UserPresence,
    ) -> ApiResult<Value> {
        self.put("/api/presence", &serde_json::json!(presence))
    }

    /// Read durable backend-wide admission-only maintenance ownership.
    pub fn get_maintenance(&self) -> ApiResult<Value> {
        self.get("/api/maintenance")
    }

    /// Acquire and fence new admissions without pausing current work or changing playback.
    pub fn acquire_maintenance(
        &self,
        request: herdr_trackr::maintenance::MaintenanceRequest,
    ) -> ApiResult<Value> {
        self.post("/api/maintenance/acquire", &serde_json::json!(request))
    }

    /// Release only this operation's hold; another owner conflicts.
    pub fn release_maintenance(
        &self,
        request: herdr_trackr::maintenance::MaintenanceRequest,
    ) -> ApiResult<Value> {
        self.post("/api/maintenance/release", &serde_json::json!(request))
    }

    fn request(&self, method: Method, path: &str, body: Option<&Value>) -> ApiResult<Value> {
        if !path.starts_with('/') {
            return Err(ApiError::new("API paths must start with '/'"));
        }

        let mut url = format!("{}{path}", self.base_url);
        if let Some(pin) = &self.project_id
            && project_scoped(&method, path)
        {
            let id = pin.to_str().ok_or_else(|| {
                ApiError::new(format!("{PROJECT_ID_ENV} must be valid UTF-8"))
            })?;
            if !uuid_shaped(id) {
                return Err(ApiError::new(format!("{PROJECT_ID_ENV} must be a UUID in 8-4-4-4-12 form")));
            }
            url.push_str(if path.contains('?') {
                "&project_id="
            } else {
                "?project_id="
            });
            url.push_str(id);
        }
        let mutating = method != Method::GET;
        let timeout = timeout_for(&method, path);
        let mut request = self.client.request(method, url).timeout(timeout);
        if let Some(body) = body {
            request = request.json(body);
        }

        let response = request.send().map_err(|error| {
            let uncertain = mutating && (error.is_timeout() || !error.is_connect());
            let message = match (error.is_timeout(), uncertain) {
                (true, true) => "Backend request timed out; mutation outcome is uncertain",
                (true, false) => "Backend request timed out",
                (false, true) => "Backend connection ended; mutation outcome is uncertain",
                (false, false) => "Could not reach the backend",
            };
            ApiError::new(message).uncertain(uncertain)
        })?;

        let status = response.status();
        let bytes = response.bytes().map_err(|_| {
            let message = if mutating {
                "Could not read the backend response; mutation outcome is uncertain"
            } else {
                "Could not read the backend response"
            };
            ApiError::new(message).uncertain(mutating)
        })?;

        if !status.is_success() {
            let payload = serde_json::from_slice::<Value>(&bytes).ok();
            let detail = payload.as_ref().map(|payload| {
                let detail = payload.get("detail").unwrap_or(&payload);
                detail
                    .as_str()
                    .or_else(|| detail.get("message").and_then(Value::as_str))
                    .map(str::to_owned)
                    .unwrap_or_else(|| detail.to_string())
            });
            let message = detail.unwrap_or_else(|| {
                if bytes.is_empty() {
                    "Backend returned no error detail".to_owned()
                } else {
                    String::from_utf8_lossy(&bytes).into_owned()
                }
            });
            // An intermediary can lose the response after Rust committed the write.
            let uncertain =
                mutating && matches!(status, StatusCode::BAD_GATEWAY | StatusCode::GATEWAY_TIMEOUT);
            let mut error = ApiError::new(message)
                .with_status(status)
                .uncertain(uncertain);
            error.response = payload;
            return Err(error);
        }

        if status == StatusCode::NO_CONTENT {
            return Ok(Value::Null);
        }

        serde_json::from_slice(&bytes).map_err(|_| {
            let message = if mutating {
                "Backend returned invalid JSON; mutation outcome is uncertain"
            } else {
                "Backend returned invalid JSON"
            };
            ApiError::new(message).uncertain(mutating)
        })
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

/// A request error with enough information for scripts to distinguish known HTTP failures
/// from writes whose server-side outcome cannot be known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    message: String,
    status: Option<u16>,
    uncertain: bool,
    response: Option<Value>,
}

impl ApiError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            status: None,
            uncertain: false,
            response: None,
        }
    }

    fn with_status(mut self, status: StatusCode) -> Self {
        self.status = Some(status.as_u16());
        self
    }

    fn uncertain(mut self, uncertain: bool) -> Self {
        self.uncertain = uncertain;
        self
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn status(&self) -> Option<u16> {
        self.status
    }

    /// Complete backend JSON rejection, without dropping fields outside `detail`.
    pub fn response(&self) -> Option<&Value> {
        self.response.as_ref()
    }

    pub fn is_uncertain(&self) -> bool {
        self.uncertain
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(status) = self.status
            && self.uncertain
        {
            return write!(
                formatter,
                "Mutation outcome is uncertain (HTTP {status}): {}",
                self.message
            );
        }
        if let Some(status) = self.status {
            write!(formatter, "Backend rejected the request (HTTP {status}): ")?;
        }
        formatter.write_str(&self.message)
    }
}

impl Error for ApiError {}

/// Reads one JSON value from a file, or from standard input when `source` is `-`.
pub fn read_json(source: &str) -> anyhow::Result<Value> {
    let (bytes, label) = if source == "-" {
        let mut bytes = Vec::new();
        let stdin = io::stdin();
        stdin
            .lock()
            .read_to_end(&mut bytes)
            .context("Could not read JSON from stdin")?;
        (bytes, "stdin")
    } else {
        (
            fs::read(source).with_context(|| format!("Could not read JSON from {source}"))?,
            source,
        )
    };
    serde_json::from_slice(&bytes).with_context(|| format!("Invalid JSON in {label}"))
}

/// Writes one pretty-printed JSON value and a trailing newline to standard output.
pub fn print_json(value: &Value) -> anyhow::Result<()> {
    let stdout = io::stdout();
    let mut output = BufWriter::new(stdout.lock());
    serde_json::to_writer_pretty(&mut output, value).context("Could not encode JSON output")?;
    output
        .write_all(b"\n")
        .context("Could not write JSON output")?;
    output.flush().context("Could not write JSON output")
}

fn project_scoped(method: &Method, path: &str) -> bool {
    matches!(
        path.split('?').next().unwrap_or(path),
        "/api/queue"
            | "/api/hierarchy"
            | "/api/hierarchy/tabs"
            | "/api/hierarchy/agents"
            | "/api/spaces"
            | "/api/models"
            | "/api/tasks"
            | "/api/task-lists"
            | "/api/managed-agents"
            | "/api/connections"
            | "/api/connection-generations"
            | "/api/connection-decisions"
            | "/api/project-history"
    ) || (method == Method::POST && path.split('?').next() == Some("/api/project-saves"))
        || path.starts_with("/api/tasks/")
        || path.starts_with("/api/managed-agents/")
        || path.starts_with("/api/connections/")
        || path.starts_with("/api/connection-generations/")
        || path.starts_with("/api/connection-decisions/")
}

fn normalize_api_url(value: &str) -> anyhow::Result<String> {
    let url = reqwest::Url::parse(value).context("Invalid TASK_TRACKER_API_URL")?;
    let host = url.host_str().unwrap_or_default();
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback());
    ensure!(
        url.scheme() == "http"
            && loopback
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path() == "/",
        "TASK_TRACKER_API_URL must be a local HTTP origin"
    );
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

fn timeout_for(method: &Method, path: &str) -> Duration {
    let path = path.split_once('?').map_or(path, |(path, _)| path);
    if path == "/api/task-lists" {
        ORCHESTRATION_TIMEOUT
    } else if method != &Method::GET
        && (path == "/api/tasks"
            || path.starts_with("/api/tasks/")
            || path == "/api/managed-agents"
            || path.starts_with("/api/managed-agents/")
            || path == "/api/queue"
            || path == "/api/projects"
            || path.starts_with("/api/projects/")
            || path == "/api/project-load"
            || path.starts_with("/api/screenshots/")
            || path == "/api/hierarchy/agents")
    {
        AGENT_LIFECYCLE_TIMEOUT
    } else if path == "/api/hierarchy" || path.starts_with("/api/hierarchy/") {
        HIERARCHY_TIMEOUT
    } else {
        ORDINARY_TIMEOUT
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::atomic::{AtomicU64, Ordering},
        thread::{self, JoinHandle},
    };

    use serde_json::json;

    use super::*;

    static FILE_NUMBER: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn native_lifecycle_mutations_wait_for_slow_startup() {
        for (path, body) in [
            (
                "/api/managed-agents?project_id=example",
                json!({"name":"Review","model":"provider/model","color":"#89b4fa"}),
            ),
            ("/api/queue?project_id=example", json!({"playing":true})),
        ] {
            let (url, server) = response_after(
                "200 OK",
                r#"{"accepted":true}"#,
                ORDINARY_TIMEOUT + Duration::from_millis(250),
            );
            let result = ApiClient::new(&url).unwrap().post(path, &body);
            server.join().unwrap();
            assert_eq!(result.unwrap()["accepted"], true, "{path}");
        }
    }

    #[test]
    fn project_lifecycle_mutations_wait_for_confirmed_responses() {
        for (method, path, body) in [
            (
                Method::PUT,
                "/api/projects/example/parallelism",
                Some(json!({"max_parallel_tasks":2})),
            ),
            (
                Method::PUT,
                "/api/projects/example/agent-limit",
                Some(json!({"max_agents":32})),
            ),
            (Method::DELETE, "/api/projects/example", None),
            (
                Method::POST,
                "/api/project-load",
                Some(json!({"filename":"project-example.json"})),
            ),
        ] {
            let (url, server) = response_after(
                "200 OK",
                r#"{"accepted":true}"#,
                ORDINARY_TIMEOUT + Duration::from_millis(250),
            );
            let result = ApiClient::new(&url)
                .unwrap()
                .request(method, path, body.as_ref());
            server.join().unwrap();
            assert_eq!(result.unwrap()["accepted"], true, "{path}");
        }
    }

    fn one_response(status: &str, body: &str) -> (String, JoinHandle<()>) {
        response_after(status, body, Duration::ZERO)
    }

    fn response_after(status: &str, body: &str, delay: Duration) -> (String, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let status = status.to_owned();
        let body = body.to_owned();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request).unwrap();
            thread::sleep(delay);
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        });
        (format!("http://{address}"), handle)
    }

    #[test]
    fn rejects_urls_that_are_not_bare_loopback_http_origins() {
        for value in [
            "https://127.0.0.1:8000",
            "http://example.com:8000",
            "http://user@localhost:8000",
            "http://localhost:8000/api",
            "http://localhost:8000?debug=true",
            "http://localhost:8000/#fragment",
        ] {
            assert!(normalize_api_url(value).is_err(), "accepted {value}");
        }
        assert_eq!(
            normalize_api_url("http://127.0.0.1:8000/").unwrap(),
            "http://127.0.0.1:8000"
        );
        assert_eq!(
            normalize_api_url("http://[::1]:8000").unwrap(),
            "http://[::1]:8000"
        );
    }

    #[test]
    fn delete_maps_no_content_to_json_null() {
        let (url, server) = one_response("204 No Content", "");
        let api = ApiClient::new(&url).unwrap();
        assert_eq!(api.delete("/api/tasks/example").unwrap(), Value::Null);
        server.join().unwrap();
    }

    #[test]
    fn backend_errors_keep_status_and_extract_structured_details() {
        let (url, server) = one_response(
            "409 Conflict",
            r#"{"detail":{"code":"task_conflict","message":"Task is already Doing"}}"#,
        );
        let error = ApiClient::new(&url)
            .unwrap()
            .patch("/api/tasks/example", &json!({"title": "Changed"}))
            .unwrap_err();
        assert_eq!(error.status(), Some(409));
        assert_eq!(error.message(), "Task is already Doing");
        assert!(!error.is_uncertain());
        server.join().unwrap();

        let (url, server) = one_response("422 Unprocessable Entity", r#"{"detail":"Bad input"}"#);
        let error = ApiClient::new(&url).unwrap().get("/api/tasks").unwrap_err();
        assert_eq!(error.status(), Some(422));
        assert_eq!(error.message(), "Bad input");
        server.join().unwrap();
    }

    #[test]
    fn review_ignores_project_pin_and_stale_decisions_surface_as_conflicts() {
        let project = uuid::Uuid::new_v4();
        let (url, server) = one_response("200 OK", r#"{"revision":7,"decision_required":true,"reason":"Rewrite or Auto-fill"}"#);
        let mut api = ApiClient::new(&url).unwrap();
        api.project_id = Some(OsString::from("invalid inherited pin"));
        let review = api.get_project_goals_review(project).unwrap();
        assert_eq!(review, json!({"revision":7,"decision_required":true,"reason":"Rewrite or Auto-fill"}));
        server.join().unwrap();

        let (url, server) = one_response("409 Conflict", r#"{"detail":"Workspace goals changed"}"#);
        let error = ApiClient::new(&url).unwrap().set_project_goals(project, herdr_trackr::types::UpdateProjectGoals {
            goals: String::new(),
            expected_revision: review["revision"].as_u64().unwrap(),
        }).unwrap_err();
        assert_eq!(error.status(), Some(409));
        assert_eq!(error.message(), "Workspace goals changed");
        assert!(!error.is_uncertain());
        server.join().unwrap();
    }

    #[test]
    fn malformed_project_pin_cannot_retarget_a_scoped_write() {
        use std::os::unix::ffi::OsStringExt;

        for pin in [OsString::from("invalid"), OsString::from_vec(vec![0xff])] {
            let (url, server) = one_response("200 OK", r#"{"projects":[]}"#);
            let mut api = ApiClient::new(&url).unwrap();
            api.project_id = Some(pin);
            let error = api.delete("/api/tasks/example").unwrap_err();
            assert!(error.message().contains(PROJECT_ID_ENV));
            assert!(!error.is_uncertain());
            // Global discovery ignores the unusable scope and receives the only reply.
            assert_eq!(api.get("/api/projects").unwrap()["projects"], json!([]));
            server.join().unwrap();
        }
    }

    #[test]
    fn gateway_errors_do_not_claim_a_write_was_rejected() {
        for status in ["502 Bad Gateway", "504 Gateway Timeout"] {
            for method in [Method::GET, Method::DELETE] {
                let (url, server) = one_response(status, r#"{"detail":"lost upstream"}"#);
                let api = ApiClient::new(&url).unwrap();
                let error = api
                    .request(method.clone(), "/api/tasks/example", None)
                    .unwrap_err();
                server.join().unwrap();
                assert_eq!(error.is_uncertain(), method == Method::DELETE);
                assert_eq!(error.response().unwrap()["detail"], "lost upstream");
                if method == Method::DELETE {
                    assert!(error.to_string().contains("uncertain"));
                }
            }
        }
    }

    #[test]
    fn reads_json_from_a_named_file_and_names_parse_errors() {
        let number = FILE_NUMBER.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "trackr-agent-tools-{}-{number}.json",
            std::process::id()
        ));
        fs::write(&path, br#"{"title":"Example","raw":[1,null]}"#).unwrap();
        let source = path.to_str().unwrap();
        assert_eq!(
            read_json(source).unwrap(),
            json!({"title": "Example", "raw": [1, null]})
        );

        fs::write(&path, b"{").unwrap();
        let error = read_json(source).unwrap_err().to_string();
        assert!(error.contains(source), "{error}");
        fs::remove_file(path).unwrap();
    }
}
