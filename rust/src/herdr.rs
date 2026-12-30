use std::{
    borrow::Cow,
    env, fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
};

use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    process::Command,
    time::{Duration, Instant, sleep, timeout},
};

use crate::{
    native_sources::{Authority, Role},
    process::{self, CommandError},
    types::{
        AvailableAgent, AvailablePane, AvailableSpace, AvailableTab, HerdrHierarchy,
        NativeAgentTarget, ValidationError,
    },
};

const CLI_TIMEOUT: Duration = Duration::from_secs(40);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const USER_BIN_DIRS: [&str; 4] = [
    ".local/bin",
    ".bun/bin",
    ".local/share/bun/bin",
    ".local/share/npm/bin",
];

#[derive(Clone, Debug)]
pub struct Herdr {
    workdir: PathBuf,
    pin: Option<(String, String)>,
    standalone: bool,
    authority: Authority,
    role: Role,
}

#[derive(Debug, thiserror::Error)]
pub enum HerdrError {
    #[error("Start Trackr inside Herdr to use Oh My Pi spaces.")]
    NotInSession,
    #[error("Herdr is not installed; start Trackr inside Herdr.")]
    Missing,
    #[error(
        "Trace Helper could not find the installed Herdr executable in PATH or user-local bin directories. Install Herdr for this user or set HERDR_BIN to its absolute executable path."
    )]
    StandaloneMissing,
    #[error("Trace Helper Herdr configuration: {0}")]
    StandaloneConfiguration(String),
    #[error(
        "Trace Helper Herdr server unavailable: no server is running at {0}. Start the selected Herdr server explicitly (herdr server, with the same configuration/session selectors), then reopen Trace Helper. No server or competing session was started."
    )]
    StandaloneServerAbsent(String),
    #[error(
        "Trace Helper cannot use the incompatible Herdr server at {0}. Update the selected Herdr installation/session explicitly; no existing server was restarted or replaced."
    )]
    StandaloneIncompatible(String),
    #[error("Trace Helper could not connect to the selected Herdr server: {0}")]
    StandaloneUnavailable(String),
    #[error("Could not communicate with Herdr.")]
    Unavailable,
    #[error("Herdr did not respond in time.")]
    Timeout,
    #[error("Herdr could not complete the requested task-agent operation.")]
    Rejected,
    /// An authenticated `agent.start` response rejected the request before any
    /// launch mutation. CLI exit status and post-acceptance waits never prove this.
    #[error("Herdr rejected agent start before launch: {0}")]
    AgentStartRejected(String),
    #[error("Herdr could not confirm the operation outcome: {0}")]
    OperationUncertain(String),
    #[error("Herdr returned an invalid response.")]
    InvalidResponse,
    #[error("Herdr does not support {0}; no guarded mutation was applied.")]
    UnsupportedMethod(&'static str),
    #[error("Herdr {method} transport {stage}: {detail}")]
    GuardTransport { method: String, stage: &'static str, detail: String },
    #[error("The selected Oh My Pi space is no longer open.")]
    MissingWorkspace,
    #[error("Could not access the task working directory.")]
    InvalidWorkdir,
    #[error(
        "The Herdr server changed during this request. Trackr will sync the workspace automatically."
    )]
    IncarnationChanged,
    #[error("{0}")]
    BindingConflict(String),
    #[error(
        "The selected pane is already occupied by an agent; choose another pane or create a new tab."
    )]
    OccupiedPane,
    #[error("The selected native agent is no longer live.")]
    NativeAgentNotFound,
    #[error("{0}")]
    NativeAgentConflict(String),
}

impl Herdr {
    pub fn new(workdir: PathBuf) -> Self {
        Self {
            workdir,
            pin: None,
            standalone: false,
            authority: Authority::installation(),
            role: Role::Legacy,
        }
    }

    /// Independent native clients discover Herdr through its installed CLI, not
    /// Trackr's in-session admission marker. Pins retain this explicit mode.
    pub(crate) fn standalone(workdir: PathBuf) -> Self {
        Self {
            workdir,
            pin: None,
            standalone: true,
            authority: Authority::installation(),
            role: Role::Legacy,
        }
    }

    pub(crate) fn workdir(&self) -> &Path {
        &self.workdir
    }

    pub(crate) fn requires_source_witness(&self) -> bool {
        !matches!(self.authority, Authority::Single)
    }

    pub(crate) fn is_coexistence(&self) -> bool {
        matches!(self.authority, Authority::Pair(_) | Authority::Invalid(_))
    }

    pub(crate) fn is_private_editor(&self) -> bool {
        matches!(self.authority, Authority::Pair(_)) && self.role == Role::PrivateEditor
    }

    pub(crate) fn configured_endpoint(&self) -> Option<&str> {
        match &self.authority {
            Authority::Normal(source) => Some(&source.normal.endpoint),
            Authority::Pair(registry) => Some(&registry.descriptor(self.role).endpoint),
            _ => None,
        }
    }

    fn select_role(&self, role: Role) -> Result<Self, HerdrError> {
        match &self.authority {
            Authority::Invalid(error) => Err(HerdrError::BindingConflict(error.to_string())),
            Authority::Single | Authority::Normal(_) if role == Role::PrivateEditor => Err(HerdrError::BindingConflict(
                "No Editable source configured; no workspace was created.".into()
            )),
            Authority::Single | Authority::Normal(_) => Ok(self.clone()),
            _ => Ok(Self { role, pin: None, ..self.clone() }),
        }
    }

    pub(crate) fn private_editor(&self) -> Result<Self, HerdrError> {
        self.select_role(Role::PrivateEditor)
    }

    /// Only an enrolled Editable peer (or the sole source) may host a new workspace.
    pub(crate) fn accepts_new_workspaces(&self) -> bool {
        !self.is_coexistence() || self.is_private_editor()
    }

    /// An admission hint from the operator login, not authority to access a pane.
    /// Only new private native resources need it: never hold reuse, exit or cleanup.
    pub(crate) async fn require_visible_creation(&self) -> Result<(), HerdrError> {
        if !self.is_private_editor() { return Ok(()); }
        let Authority::Pair(pair) = &self.authority else { unreachable!() };
        let visible = timeout(Duration::from_secs(1), async {
            let mut stream = UnixStream::connect(pair.viewer_address()).await?;
            if stream.peer_cred()?.uid() != unsafe { libc::geteuid() } { return Ok(false); }
            let mut reply = [0; 3];
            stream.read_exact(&mut reply).await?;
            Ok::<_, std::io::Error>(reply == *b"V1\n")
        }).await;
        if matches!(visible, Ok(Ok(true))) { Ok(()) } else {
            Err(HerdrError::BindingConflict(
                "To create an Editable workspace, open the configured Herdr workspace viewer with both sources connected, then refresh. Trackr won't use the legacy source instead.".into()))
        }
    }

    #[cfg(test)]
    pub(crate) fn serve_test_viewer(&self) -> tokio::task::JoinHandle<()> {
        let Authority::Pair(pair) = &self.authority else { panic!("expected paired sources") };
        let listener = tokio::net::UnixListener::bind(pair.viewer_address()).unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let _ = stream.write_all(b"V1\n").await;
            }
        })
    }

    pub(crate) fn for_new_workspace(&self) -> Result<Cow<'_, Self>, HerdrError> {
        if self.accepts_new_workspaces() {
            Ok(Cow::Borrowed(self))
        } else {
            self.private_editor().map(Cow::Owned)
        }
    }

    pub(crate) fn sources(&self) -> Result<Vec<Self>, HerdrError> {
        let mut sources = vec![self.select_role(Role::Legacy)?];
        if self.is_coexistence() {
            sources.push(self.private_editor()?);
        }
        Ok(sources)
    }

    pub(crate) fn for_endpoint(&self, endpoint: &str) -> Result<Self, HerdrError> {
        match &self.authority {
            Authority::Pair(registry) => self.select_role(registry.role(endpoint).ok_or_else(||
                HerdrError::BindingConflict("The bound endpoint is not configured for this installation.".into())
            )?),
            Authority::Normal(source) if source.normal.endpoint == endpoint => Ok(self.clone()),
            Authority::Normal(_) => Err(HerdrError::BindingConflict("Not the configured normal native receiver.".into())),
            Authority::Single => Ok(self.clone()),
            Authority::Invalid(error) => Err(HerdrError::BindingConflict(error.to_string())),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_sources(&self, legacy: &str, private: &str) -> Self {
        Self { authority: Authority::test_pair(legacy, private), ..self.clone() }
    }

    pub(crate) fn pinned(&self, endpoint: String, incarnation: String) -> Self {
        Self {
            pin: Some((endpoint, incarnation)),
            ..self.clone()
        }
    }

    pub(crate) async fn binding_connection(&self) -> Result<BindingConnection, HerdrError> {
        let endpoint = if let Authority::Invalid(error) = &self.authority {
            return Err(HerdrError::BindingConflict(error.to_string()));
        } else if let Some(configured) = self.configured_endpoint() {
            if self.pin.as_ref().is_some_and(|(endpoint, _)| configured != endpoint) {
                return Err(HerdrError::BindingConflict("Native source differs from the authorized project endpoint.".into()));
            }
            configured.to_owned()
        } else if let Some((endpoint, _)) = &self.pin {
            endpoint.clone()
        } else if self.standalone {
            standalone_endpoint().await?
        } else {
            let status = self.command_output(&["status", "server", "--json"]).await?;
            let status: Value =
                serde_json::from_slice(&status).map_err(|_| HerdrError::InvalidResponse)?;
            status
                .get("socket")
                .and_then(Value::as_str)
                .ok_or(HerdrError::InvalidResponse)?
                .to_owned()
        };
        let endpoint = fs::canonicalize(&endpoint)
            .map_err(|error| self.connection_error(&endpoint, error))?
            .to_str()
            .ok_or(HerdrError::InvalidResponse)?
            .to_owned();
        if self.configured_endpoint().is_some_and(|configured| configured != endpoint) {
            return Err(HerdrError::BindingConflict("The configured native socket resolves to a different endpoint.".into()));
        }
        let stream = timeout(CLI_TIMEOUT, UnixStream::connect(&endpoint))
            .await
            .map_err(|_| HerdrError::Timeout)?
            .map_err(|error| self.connection_error(&endpoint, error))?;
        let credentials = stream.peer_cred().map_err(|_| HerdrError::Unavailable)?;
        if self.standalone && credentials.uid() != unsafe { libc::geteuid() } {
            return Err(HerdrError::StandaloneUnavailable(
                "the socket peer does not belong to the current user; nothing was changed".into(),
            ));
        }
        let pid = credentials
            .pid()
            .and_then(|pid| u32::try_from(pid).ok())
            .ok_or(HerdrError::Unavailable)?;
        let incarnation = process::ProcessIdentity::read(pid)
            .and_then(|identity| identity.incarnation())
            .ok_or(HerdrError::Unavailable)?;
        match &self.authority {
            Authority::Pair(registry) => registry.verify(self.role, pid, credentials.uid(), &incarnation),
            Authority::Normal(source) => source.verify(pid, credentials.uid(), &incarnation),
            _ => Ok(()),
        }.map_err(|error| HerdrError::BindingConflict(format!("Native source verification failed: {error}")))?;
        if self
            .pin
            .as_ref()
            .is_some_and(|(_, expected)| expected != &incarnation)
        {
            return Err(HerdrError::IncarnationChanged);
        }
        Ok(BindingConnection {
            endpoint,
            incarnation,
            stream: BufReader::new(stream),
        })
    }

    fn connection_error(&self, endpoint: &str, error: std::io::Error) -> HerdrError {
        if !self.standalone {
            return HerdrError::Unavailable;
        }
        if matches!(
            error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
        ) {
            HerdrError::StandaloneServerAbsent(endpoint.into())
        } else {
            HerdrError::StandaloneUnavailable(format!("{endpoint}: {error}"))
        }
    }

    pub async fn ensure_session(&self) -> Result<(), HerdrError> {
        self.workspaces().await.map(|_| ())
    }

    pub async fn spaces(&self) -> Result<Vec<AvailableSpace>, HerdrError> {
        let mut connection = self.binding_connection().await?;
        let snapshot = connection
            .request("workspace.list", serde_json::json!({}))
            .await?;
        let records = snapshot
            .get("workspaces")
            .and_then(Value::as_array)
            .ok_or(HerdrError::InvalidResponse)?;
        Ok(records
            .iter()
            .filter_map(|item| workspace(item, &connection.endpoint, &connection.incarnation))
            .collect())
    }

    pub async fn hierarchy(&self) -> Result<HerdrHierarchy, HerdrError> {
        self.hierarchy_snapshot()
            .await
            .map(|(hierarchy, _)| hierarchy)
    }

    async fn hierarchy_snapshot(&self) -> Result<(HerdrHierarchy, Value), HerdrError> {
        let mut connection = self.binding_connection().await?;
        let result = connection
            .request("session.snapshot", serde_json::json!({}))
            .await?;
        let snapshot = result
            .get("snapshot")
            .and_then(Value::as_object)
            .ok_or(HerdrError::InvalidResponse)?;
        let records = |name| {
            snapshot
                .get(name)
                .and_then(Value::as_array)
                .ok_or(HerdrError::InvalidResponse)
        };
        // The public coordinates are unique on one server. Never collapse
        // contradictory native rows by map insertion (or first-row lookup).
        let mut seen = std::collections::HashSet::new();
        for (collection, key) in [("workspaces","workspace_id"), ("tabs","tab_id"), ("panes","pane_id"), ("agents","pane_id")] {
            seen.clear();
            if records(collection)?.iter().filter_map(|row| row[key].as_str()).any(|id| !seen.insert(id)) {
                return Err(HerdrError::InvalidResponse);
            }
        }
        let workspaces = records("workspaces")?
            .iter()
            .filter_map(|item| workspace(item, &connection.endpoint, &connection.incarnation))
            .collect::<Vec<_>>();
        let workspaces_by_id = workspaces
            .iter()
            .map(|item| (item.id.as_str(), item))
            .collect::<std::collections::HashMap<_, _>>();
        let tabs = records("tabs")?
            .iter()
            .filter_map(|item| {
                let id = string(item, "tab_id")?;
                let workspace_id = string(item, "workspace_id")?;
                let name = string(item, "label")?;
                workspaces_by_id
                    .contains_key(workspace_id.as_str())
                    .then_some(AvailableTab {
                        id,
                        workspace_id,
                        name,
                    })
            })
            .collect::<Vec<_>>();
        let tabs_by_id = tabs
            .iter()
            .map(|item| (item.id.as_str(), item))
            .collect::<std::collections::HashMap<_, _>>();
        let panes = records("panes")?
            .iter()
            .filter_map(|item| {
                let id = string(item, "pane_id")?;
                let workspace_id = string(item, "workspace_id")?;
                let tab_id = string(item, "tab_id")?;
                let tab = tabs_by_id.get(tab_id.as_str())?;
                let name = first_string(
                    item,
                    &[
                        "label",
                        "title",
                        "terminal_title_stripped",
                        "terminal_title",
                    ],
                )
                .unwrap_or_else(|| id.clone());
                (tab.workspace_id == workspace_id).then_some(AvailablePane {
                    id,
                    workspace_id,
                    tab_id,
                    name,
                })
            })
            .collect::<Vec<_>>();
        let panes_by_id = panes
            .iter()
            .map(|item| (item.id.as_str(), item))
            .collect::<std::collections::HashMap<_, _>>();
        let agents = records("agents")?
            .iter()
            .filter_map(|item| {
                let pane_id = string(item, "pane_id")?;
                let workspace_id = string(item, "workspace_id")?;
                let tab_id = string(item, "tab_id")?;
                let pane = panes_by_id.get(pane_id.as_str())?;
                let name = native_agent_name(item)
                    .map(str::to_owned)
                    .unwrap_or_else(|| pane_id.clone());
                let native_pane = snapshot["panes"]
                    .as_array()?
                    .iter()
                    .find(|record| record["pane_id"].as_str() == Some(pane_id.as_str()))?;
                let native_workspace = workspaces_by_id.get(workspace_id.as_str())?;
                let occupancy_id = native_occupancy(native_pane, item);
                let native_mutable = string(item, "terminal_id").is_some()
                    && occupancy_id.is_some()
                    && item["launch_pending"] != true
                    && native_pane.get("terminal_id") == item.get("terminal_id")
                    && native_pane.get("agent_session") == item.get("agent_session")
                    && native_pane.get("agent") == item.get("agent")
                    && native_workspace.native_durable_id.is_some();
                (pane.workspace_id == workspace_id && pane.tab_id == tab_id).then_some(
                    AvailableAgent {
                        id: pane_id.clone(),
                        workspace_id,
                        tab_id,
                        pane_id,
                        name,
                        managed_agent_id: None,
                        native_mutable,
                        context_eligible: false,
                        occupancy_id: if native_mutable { occupancy_id } else { None },
                        native_session_file: item
                            .pointer("/agent_session/value")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                    },
                )
            })
            .collect::<Vec<_>>();
        let focused_agent_id = focused_live_agent(&result["snapshot"], &agents);
        Ok((
            HerdrHierarchy {
                focused_agent_id,
                workspaces,
                tabs,
                panes,
                agents,
            },
            result,
        ))
    }

    pub async fn create_tab(
        &self,
        workspace_id: String,
        name: String,
        cwd: &Path,
    ) -> Result<HerdrHierarchy, HerdrError> {
        self.command(&[
            "tab",
            "create",
            "--workspace",
            &workspace_id,
            "--cwd",
            path(cwd)?,
            "--label",
            &name,
            "--no-focus",
            "--env",
            "DISABLE_AUTO_UPDATE=true",
        ])
        .await?;
        self.hierarchy().await
    }

    pub async fn create_agent(
        &self,
        pane_id: String,
        name: String,
        model: String,
        workspace_id: &str,
        cwd: &Path,
    ) -> Result<HerdrHierarchy, HerdrError> {
        let hierarchy = self.hierarchy().await?;
        let tab_id = hierarchy
            .panes
            .iter()
            .find(|pane| pane.id == pane_id && pane.workspace_id == workspace_id)
            .map(|pane| pane.tab_id.as_str())
            .ok_or(HerdrError::InvalidResponse)?;
        if hierarchy
            .agents
            .iter()
            .any(|agent| agent.pane_id == pane_id)
        {
            return Err(HerdrError::OccupiedPane);
        }
        let mut started = self
            .command(&[
                "agent",
                "start",
                &name,
                "--kind",
                "omp",
                "--pane",
                &pane_id,
                "--",
                "--model",
                &model,
                "--cwd",
                path(cwd)?,
            ])
            .await?;
        // agent.wait may observe an idle detection before native launch promotion
        // commits interactive readiness. Observe the same exact pane until that
        // barrier completes; never repeat agent.start after its accepted mutation.
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let agent = &started["agent"];
            if agent["pane_id"].as_str() != Some(pane_id.as_str())
                || agent["workspace_id"].as_str() != Some(workspace_id)
                || agent["tab_id"].as_str() != Some(tab_id)
                || agent["name"].as_str() != Some(name.as_str())
                || agent["agent"].as_str() != Some("omp")
            {
                return Err(HerdrError::InvalidResponse);
            }
            if agent["interactive_ready"].as_bool() == Some(true)
                && agent["launch_pending"].as_bool() != Some(true)
            {
                break;
            }
            if Instant::now() >= deadline {
                return Err(HerdrError::Timeout);
            }
            sleep(Duration::from_millis(100)).await;
            started = self.command(&["agent", "get", &pane_id]).await?;
        }
        let result = self.hierarchy().await?;
        if !result.agents.iter().any(|agent| {
            agent.pane_id == pane_id
                && agent.workspace_id == workspace_id
                && agent.tab_id == tab_id
                && agent.name == name
        }) {
            return Err(HerdrError::InvalidResponse);
        }
        Ok(result)
    }

    pub(crate) async fn native_agent_witness(
        &self,
        id: &str,
        target: &NativeAgentTarget,
        durable_id: uuid::Uuid,
    ) -> Result<NativeAgentWitness, HerdrError> {
        let snapshot = self
            .binding_connection()
            .await?
            .request("session.snapshot", serde_json::json!({}))
            .await?;
        native_agent_witness(&snapshot, id, target, durable_id)
    }

    /// Read-only Context is bound to a verified occupation, not its mutable label.
    pub(crate) async fn context_agent_witness(
        &self,
        id: &str,
        workspace_id: &str,
        tab_id: &str,
        durable_id: uuid::Uuid,
    ) -> Result<NativeAgentWitness, HerdrError> {
        let snapshot = self.binding_connection().await?
            .request("session.snapshot", serde_json::json!({})).await?;
        native_agent_witness_at(&snapshot, id, workspace_id, tab_id, None, durable_id)
    }

    pub(crate) async fn focus_native_agent(
        &self,
        target: &NativeAgentTarget,
        witness: &NativeAgentWitness,
        expected_occupancy_id: uuid::Uuid,
    ) -> Result<HerdrHierarchy, HerdrError> {
        witness.require_selected_occupancy(Some(expected_occupancy_id))?;
        let (before, snapshot) = self.hierarchy_snapshot().await?;
        if !before.agents.iter().any(|agent| agent.id == witness.pane_id)
            || native_agent_witness(&snapshot, &witness.pane_id, target, witness.durable_id)? != *witness
        {
            return Err(HerdrError::NativeAgentConflict("The selected live agent changed before focus.".into()));
        }
        // These are one-shot sockets. Every connection authenticates the pinned peer.
        let outcome = self.binding_connection().await?
            .request("agent.compare_and_mutate", serde_json::json!({
                "action":"focus", "pane_id":witness.pane_id,
                "expected_name":target.expected_name, "expected_occupancy_id":expected_occupancy_id,
            })).await;
        if let Err(error @ HerdrError::NativeAgentConflict(_)) = outcome {
            return Err(error);
        }
        let (after, snapshot) = self.hierarchy_snapshot().await.map_err(|error|
            HerdrError::OperationUncertain(format!("Focus outcome unknown; refresh before selecting again: {error}"))
        )?;
        if after.focused_agent_id.as_deref() == Some(witness.pane_id.as_str())
            && native_agent_witness(&snapshot, &witness.pane_id, target, witness.durable_id)
                .is_ok_and(|observed| observed == *witness)
        {
            Ok(after)
        } else {
            Err(HerdrError::OperationUncertain(format!(
                "Focus not confirmed; refresh before selecting again. {}",
                outcome.err().map(|error| error.to_string()).unwrap_or_default()
            )))
        }
    }

    pub(crate) async fn confirm_native_agent_absent(
        &self,
        id: &str,
        target: &NativeAgentTarget,
        durable_id: uuid::Uuid,
        allow_returned_shell: bool,
    ) -> Result<HerdrHierarchy, HerdrError> {
        let (hierarchy, response) = self.hierarchy_snapshot().await?;
        let workspace = response["snapshot"]["workspaces"]
            .as_array()
            .ok_or(HerdrError::InvalidResponse)?
            .iter()
            .find(|workspace| {
                workspace["workspace_id"].as_str() == Some(target.workspace_id.as_str())
            })
            .ok_or(HerdrError::MissingWorkspace)?;
        if workspace["durable_id"]
            .as_str()
            .and_then(|id| id.parse().ok())
            != Some(durable_id)
            || workspace["identity_persisted"] != true
        {
            return Err(HerdrError::NativeAgentConflict(
                "The workspace identity changed.".into(),
            ));
        }
        for collection in ["panes", "agents"] {
            let records = response["snapshot"][collection]
                .as_array()
                .ok_or(HerdrError::InvalidResponse)?;
            for record in records {
                let pane = record["pane_id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or(HerdrError::InvalidResponse)?;
                if pane == id {
                    if allow_returned_shell && collection == "panes"
                        && record["workspace_id"] == target.workspace_id
                        && record["tab_id"] == target.tab_id
                        && record["agent"].is_null()
                        && record["launch_pending"] != true
                    {
                        continue;
                    }
                    return Err(HerdrError::NativeAgentConflict(
                        "The selected pane is still open, but Trackr couldn't verify its agent. No close request was sent.".into(),
                    ));
                }
            }
        }
        Ok(hierarchy)
    }

    /// Closing the last pane removes its workspace in Herdr. Keep a terminal
    /// peer, without focus changes, before either native or managed teardown.
    pub(crate) async fn preserve_workspace_on_close(
        &self,
        workspace: &str,
        pane: &str,
        cwd: &Path,
    ) -> Result<(), HerdrError> {
        let read = || async {
            self.binding_connection()
                .await?
                .request("session.snapshot", serde_json::json!({}))
                .await
        };
        let snapshot = read().await?;
        let current = |snapshot: &Value| -> Result<(Value, Value, bool), HerdrError> {
            let workspaces = snapshot["snapshot"]["workspaces"]
                .as_array()
                .ok_or(HerdrError::InvalidResponse)?;
            let workspace = workspaces
                .iter()
                .find(|item| item["workspace_id"].as_str() == Some(workspace))
                .ok_or(HerdrError::MissingWorkspace)?;
            let panes = snapshot["snapshot"]["panes"]
                .as_array()
                .ok_or(HerdrError::InvalidResponse)?;
            if panes.iter().any(|item| {
                ["workspace_id", "pane_id"]
                    .into_iter()
                    .any(|field| item[field].as_str().is_none_or(str::is_empty))
            }) {
                return Err(HerdrError::InvalidResponse);
            }
            let target = panes
                .iter()
                .find(|item| {
                    item["pane_id"].as_str() == Some(pane)
                        && item["workspace_id"] == workspace["workspace_id"]
                })
                .ok_or(HerdrError::NativeAgentNotFound)?;
            if workspace["identity_persisted"] != true
                || workspace["durable_id"]
                    .as_str()
                    .and_then(|id| uuid::Uuid::parse_str(id).ok())
                    .is_none()
                || ["tab_id", "terminal_id"]
                    .into_iter()
                    .any(|field| target[field].as_str().is_none_or(str::is_empty))
            {
                return Err(HerdrError::InvalidResponse);
            }
            let peer = panes.iter().any(|item| {
                item["workspace_id"] == workspace["workspace_id"]
                    && item["pane_id"].as_str() != Some(pane)
            });
            Ok((
                workspace["durable_id"].clone(),
                serde_json::json!([target["tab_id"], target["terminal_id"]]),
                peer,
            ))
        };
        let (durable, physical, peer) = current(&snapshot)?;
        if peer {
            return Ok(());
        }
        // Unknown create outcomes are read back, never replayed.
        let creation = self
            .command(&[
                "tab",
                "create",
                "--workspace",
                workspace,
                "--cwd",
                path(cwd)?,
                "--label",
                "Terminal",
                "--no-focus",
                "--env",
                "DISABLE_AUTO_UPDATE=true",
            ])
            .await;
        let observed = read().await.map_err(|error| HerdrError::OperationUncertain(format!(
            "Trackr couldn't verify the empty tab needed to keep the workspace open. No close request was sent. Check the workspace before trying again: {error}"
        )))?;
        let (observed_durable, observed_physical, peer) = current(&observed)?;
        if durable != observed_durable || physical != observed_physical {
            return Err(HerdrError::NativeAgentConflict(
                "The native workspace or pane changed; no close was sent.".into(),
            ));
        }
        if !peer {
            return Err(creation.err().unwrap_or_else(|| HerdrError::OperationUncertain(
                "Trackr couldn't verify the empty tab needed to keep the workspace open. No close request was sent. Check the workspace before trying again.".into(),
            )));
        }
        Ok(())
    }

    /// The caller checks durable Trackr ownership immediately before this final
    /// native read. Never resolve an alias, restart a session or retry a mutation.
    pub(crate) async fn mutate_native_agent(
        &self,
        witness: &NativeAgentWitness,
        name: Option<&str>,
        cwd: &Path,
    ) -> Result<HerdrHierarchy, HerdrError> {
        let occupancy = witness.occupancy_id.ok_or_else(|| HerdrError::NativeAgentConflict(
            "Herdr didn't identify the session using this pane. Trackr sent no rename or close request.".into(),
        ))?;
        let mut connection = self.binding_connection().await?;
        let current = connection
            .request("agent.get", serde_json::json!({"target":witness.pane_id}))
            .await?;
        witness.require_same_agent(&current["agent"], &witness.name)?;
        if name.is_none() {
            let mut snapshot = self
                .binding_connection()
                .await?
                .request("session.snapshot", serde_json::json!({}))
                .await?;
            if !witness.has_close_peer(&snapshot)? {
                self.preserve_workspace_on_close(&witness.workspace_id, &witness.pane_id, cwd)
                    .await?;
                snapshot = self.binding_connection().await?
                    .request("session.snapshot", serde_json::json!({})).await
                    .map_err(|error| HerdrError::OperationUncertain(format!(
                        "Trackr couldn't verify the empty tab needed to keep the workspace open. No close request was sent. Check the workspace before trying again: {error}"
                    )))?;
                if !witness.has_close_peer(&snapshot)? {
                    return Err(HerdrError::OperationUncertain(
                        "The empty tab needed to keep the workspace open is gone. No close request was sent.".into(),
                    ));
                }
            }
        }
        let mut params = serde_json::json!({
            "pane_id": witness.pane_id, "expected_occupancy_id": occupancy,
            "expected_name": witness.name,
            "action": if name.is_some() { "rename" } else { "close" },
        });
        if let Some(name) = name {
            params["name"] = name.into();
        }
        let mutation = self.binding_connection().await?
            .request("agent.compare_and_mutate", params).await;
        if let Err(error @ HerdrError::NativeAgentConflict(_)) = mutation {
            return Err(error);
        }
        // Even an error can follow a live mutation. Read back, never resend it.
        let (observed, snapshot) = self.hierarchy_snapshot().await.map_err(|error| {
            HerdrError::OperationUncertain(format!(
                "Check the native agent's current state before trying again: {error}"
            ))
        })?;
        let confirmed = match name {
            Some(name) => {
                if observed.agents.iter().any(|agent| {
                    agent.id == witness.pane_id
                        && agent.pane_id == witness.pane_id
                        && agent.workspace_id == witness.workspace_id
                        && agent.tab_id == witness.tab_id
                        && agent.name == name
                }) {
                    snapshot["snapshot"]["agents"]
                        .as_array()
                        .is_some_and(|agents| {
                            agents
                                .iter()
                                .find(|agent| {
                                    agent["pane_id"].as_str() == Some(witness.pane_id.as_str())
                                })
                                .is_some_and(|agent| {
                                    witness.require_same_agent(agent, name).is_ok()
                                })
                        })
                } else {
                    false
                }
            }
            None => ["panes", "agents"].into_iter().all(|collection| {
                snapshot["snapshot"][collection]
                    .as_array()
                    .is_some_and(|items| {
                        items.iter().all(|item| {
                            item["pane_id"]
                                .as_str()
                                .is_some_and(|id| id != witness.pane_id)
                        })
                    })
            }),
        };
        if confirmed {
            Ok(observed)
        } else {
            match mutation {
                Err(error) => Err(error),
                Ok(_) => Err(HerdrError::OperationUncertain(
                    "Trackr couldn't confirm the change. Check the native agent's current state before trying again."
                        .into(),
                )),
            }
        }
    }

    pub(crate) async fn workspaces(&self) -> Result<Vec<Value>, HerdrError> {
        // A pinned peer (including a headless service) must never consult the
        // caller's HERDR_ENV or list workspaces on a different CLI endpoint.
        self.binding_connection()
            .await?
            .request("workspace.list", serde_json::json!({}))
            .await?
            .get("workspaces")
            .and_then(Value::as_array)
            .cloned()
            .ok_or(HerdrError::InvalidResponse)
    }

    pub(crate) fn require_session(&self) -> Result<(), HerdrError> {
        if self.is_coexistence() || self.standalone || env::var("HERDR_ENV").ok().as_deref() == Some("1") {
            Ok(())
        } else {
            Err(HerdrError::NotInSession)
        }
    }

    async fn command_output(&self, args: &[&str]) -> Result<Vec<u8>, HerdrError> {
        self.require_session()?;
        process::command("herdr", args, None, CLI_TIMEOUT)
            .await
            .map_err(|error| match error {
                CommandError::Missing => HerdrError::Missing,
                CommandError::Timeout => HerdrError::Timeout,
                CommandError::Rejected => HerdrError::Rejected,
                CommandError::Oversized => HerdrError::InvalidResponse,
                CommandError::Io => HerdrError::Unavailable,
            })
    }

    /// Lifecycle commands must never be pasted into an OMP selector or draft.
    /// Herdr's lifecycle-hook `interactive_ready` flag alone does not distinguish
    /// those from the composer. Fail closed on any nonempty or unknown surface.
    pub(crate) async fn empty_omp_prompt(&self, target: &str) -> Result<bool, HerdrError> {
        let response = self.binding_connection().await?.request("agent.read",
            serde_json::json!({"target":target,"source":"visible","format":"ansi","strip_ansi":false})).await?;
        let output = response
            .pointer("/read/text")
            .and_then(Value::as_str)
            .ok_or(HerdrError::InvalidResponse)?;
        if response.pointer("/read/truncated").and_then(Value::as_bool) != Some(false) {
            return Ok(false);
        }
        Ok(omp_display_empty(output))
    }

    pub(crate) async fn prompt(&self, target: &str, text: &str) -> Result<(), HerdrError> {
        self.binding_connection()
            .await?
            .request(
                "agent.prompt",
                serde_json::json!({"target":target,"text":text}),
            )
            .await?;
        Ok(())
    }

    pub(crate) async fn command(&self, args: &[&str]) -> Result<Value, HerdrError> {
        self.command_with_launch_wait(args, None, None).await
    }

    pub(crate) async fn create_pending_tab(&self, args: &[&str], durable: uuid::Uuid) -> Result<Value, HerdrError> {
        let (method, mut params) = pinned_command(args)?;
        if self.pin.is_none() || method != "tab.create" || durable.is_nil() { return Err(HerdrError::InvalidResponse); }
        params["trackr_launch_pending"] = true.into();
        params["expected_durable_id"] = serde_json::json!(durable);
        self.binding_connection().await?.request(method, params).await
    }

    pub(crate) async fn start_agent(
        &self,
        args: &[&str],
        cancellation: &mut crate::queue::Cancellation,
        executable: Option<&Path>,
    ) -> Result<Value, HerdrError> {
        self.command_with_launch_wait(args, Some(cancellation), executable).await
    }

    async fn command_with_launch_wait(
        &self,
        args: &[&str],
        cancellation: Option<&mut crate::queue::Cancellation>,
        executable: Option<&Path>,
    ) -> Result<Value, HerdrError> {
        if executable.is_some() && self.pin.is_none() { return Err(HerdrError::InvalidResponse); }
        if !matches!(self.authority, Authority::Single) || self.pin.is_some() || self.standalone {
            let (method, mut params) = pinned_command(args)?;
            if let Some(path) = executable {
                if method != "agent.start" || !path.is_absolute() {
                    return Err(HerdrError::InvalidResponse);
                }
                params["executable"] = path.to_str().ok_or(HerdrError::InvalidResponse)?.into();
            }
            let wait = (method == "agent.start").then(|| {
                serde_json::json!({
                    "target":params["pane_id"],"timeout_ms":params["timeout_ms"],
                    "until":["idle","done","blocked"]
                })
            });
            let mut result = self
                .binding_connection()
                .await?
                .request(method, params)
                .await?;
            if result["agent"]["launch_pending"] == true {
                if let Some(wait) = wait {
                    // Herdr closes each request socket. Re-witness the same pinned
                    // incarnation before waiting for detection, as the CLI does.
                    // Only the read-only observation can be abandoned. Keep
                    // the correlated start acknowledgement for exact cleanup.
                    let observation = async {
                        self.binding_connection().await?.request("agent.wait", wait).await
                    };
                    let ready = if let Some(cancellation) = cancellation {
                        tokio::select! {
                            biased;
                            _ = cancellation.cancelled() => return Ok(result),
                            ready = observation => ready?,
                        }
                    } else {
                        observation.await?
                    };
                    result["agent"] = ready
                        .get("agent")
                        .filter(|agent| agent.is_object())
                        .cloned()
                        .ok_or(HerdrError::InvalidResponse)?;
                }
            }
            return Ok(result);
        }
        let output = self.command_output(args).await?;
        serde_json::from_slice::<Value>(&output)
            .ok()
            .and_then(|value| {
                value
                    .get("result")
                    .filter(|value| value.is_object())
                    .cloned()
            })
            .ok_or(HerdrError::InvalidResponse)
    }

    pub(crate) fn configured_program(&self) -> Option<&Path> {
        match &self.authority {
            Authority::Normal(source) => Some(source.normal.herdr.as_path()),
            Authority::Pair(pair) => Some(pair.descriptor(self.role).herdr.as_path()),
            _ => None,
        }
    }
}

#[derive(serde::Deserialize)]
struct StandaloneStatus {
    status: String,
    running: bool,
    compatible: Option<bool>,
    socket: PathBuf,
}

/// Let the installed CLI resolve HERDR_CONFIG_PATH, HERDR_SOCKET_PATH and
/// HERDR_SESSION, including its default server. Never derive a session from cwd,
/// list/adopt a different session, or start a server as a discovery side effect.
async fn standalone_endpoint() -> Result<String, HerdrError> {
    let command = standalone_status_command()?;
    // The detached finite-command owner still reaps its process group if the
    // caller's shorter connection deadline expires.
    let (success, bytes) = tokio::spawn(async move {
        let mut command = command;
        let mut child = process::CommandChild::spawn(&mut command).map_err(|error| {
            HerdrError::StandaloneUnavailable(format!(
                "the installed Herdr status command could not execute: {error}"
            ))
        })?;
        let stdout = child.take_stdout().ok_or_else(|| {
            HerdrError::StandaloneUnavailable("Herdr status output is unavailable".into())
        })?;
        let mut reader = tokio::spawn(async move {
            let mut bytes = Vec::new();
            stdout.take(1024 * 1024 + 1).read_to_end(&mut bytes).await?;
            Ok::<_, std::io::Error>(bytes)
        });
        let deadline = Instant::now() + DISCOVERY_TIMEOUT;
        let completed = loop {
            match child.exited() {
                Ok(true) => break Ok(()),
                Err(error) => {
                    break Err(HerdrError::StandaloneUnavailable(format!(
                        "could not observe the Herdr status command: {error}"
                    )));
                }
                Ok(false) => {}
            }
            if Instant::now() >= deadline {
                break Err(HerdrError::StandaloneUnavailable(
                    "Herdr status did not respond within 5 seconds; no server was started".into(),
                ));
            }
            sleep(Duration::from_millis(20)).await;
        };
        let status = child.finish().await.map_err(|error| {
            reader.abort();
            HerdrError::StandaloneUnavailable(format!(
                "could not reap the Herdr status command: {error}"
            ))
        })?;
        let bytes = match timeout(Duration::from_secs(1), &mut reader).await {
            Ok(Ok(Ok(bytes))) => bytes,
            _ => {
                reader.abort();
                return Err(HerdrError::StandaloneUnavailable(
                    "could not read the Herdr status response".into(),
                ));
            }
        };
        completed?;
        if bytes.len() > 1024 * 1024 {
            return Err(HerdrError::StandaloneUnavailable(
                "Herdr status returned an oversized response".into(),
            ));
        }
        Ok((status.success(), bytes))
    })
    .await
    .map_err(|_| {
        HerdrError::StandaloneUnavailable("Herdr server discovery stopped unexpectedly".into())
    })??;
    let status: StandaloneStatus = serde_json::from_slice(&bytes).map_err(|_| {
        HerdrError::StandaloneUnavailable(
            "the installed CLI did not return a valid status server --json response; inspect that command with the same configuration/session selectors".into(),
        )
    })?;
    if !status.socket.is_absolute() {
        return Err(HerdrError::StandaloneConfiguration(
            "Herdr reported a non-absolute server socket".into(),
        ));
    }
    let endpoint = status.socket.to_str().ok_or_else(|| {
        HerdrError::StandaloneConfiguration("Herdr reported a non-UTF-8 server socket".into())
    })?;
    if !status.running && status.status == "not_running" {
        return Err(HerdrError::StandaloneServerAbsent(endpoint.into()));
    }
    if status.running && status.compatible == Some(false) {
        return Err(HerdrError::StandaloneIncompatible(endpoint.into()));
    }
    if !success || !status.running || status.compatible != Some(true) {
        return Err(HerdrError::StandaloneUnavailable(format!(
            "Herdr status did not confirm a healthy compatible server at {endpoint}; no existing server was changed"
        )));
    }
    Ok(endpoint.into())
}

fn standalone_status_command() -> Result<Command, HerdrError> {
    let home = env::home_dir();
    let inherited = env::var_os("PATH").unwrap_or_default();
    let mut paths = env::split_paths(&inherited).collect::<Vec<_>>();
    // Same install locations and PATH precedence as model_catalog and launcher.
    if let Some(home) = &home {
        for directory in USER_BIN_DIRS {
            let directory = home.join(directory);
            if !paths.contains(&directory) {
                paths.push(directory);
            }
        }
    }
    for directory in ["/usr/local/bin", "/usr/bin", "/bin"] {
        let directory = PathBuf::from(directory);
        if !paths.contains(&directory) {
            paths.push(directory);
        }
    }
    let executable = |path: &Path| {
        fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    };
    let program = if let Some(explicit) = env::var_os("HERDR_BIN") {
        let explicit = PathBuf::from(explicit);
        if !explicit.is_absolute() || !executable(&explicit) {
            return Err(HerdrError::StandaloneConfiguration(
                "HERDR_BIN must name an existing, executable absolute Herdr path".into(),
            ));
        }
        explicit
    } else {
        paths
            .iter()
            .map(|directory| directory.join("herdr"))
            .find(|candidate| executable(candidate))
            .ok_or(HerdrError::StandaloneMissing)?
    };
    let program = fs::canonicalize(program).map_err(|error| {
        HerdrError::StandaloneConfiguration(format!(
            "cannot resolve the installed Herdr executable: {error}"
        ))
    })?;
    if let Some(parent) = program.parent() {
        if !paths.iter().any(|path| path == parent) {
            paths.push(parent.into());
        }
    }
    let path = env::join_paths(paths).map_err(|_| {
        HerdrError::StandaloneConfiguration(
            "cannot construct PATH; check PATH and HERDR_BIN".into(),
        )
    })?;
    let mut command = Command::new(program);
    command
        .args(["status", "server", "--json"])
        .env("PATH", path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if env::var_os("HOME").is_none() {
        if let Some(home) = home {
            command.env("HOME", home);
        }
    }
    Ok(command)
}

#[derive(PartialEq)]
pub(crate) struct NativeAgentWitness {
    pub workspace_id: String,
    pub tab_id: String,
    pub pane_id: String,
    pub name: String,
    terminal_id: String,
    agent: Value,
    session: Option<Value>,
    pub(crate) durable_id: uuid::Uuid,
    pub(crate) occupancy_id: Option<uuid::Uuid>,
}

impl NativeAgentWitness {
    pub(crate) fn session_file(&self) -> Option<&str> {
        self.session.as_ref()?.get("value")?.as_str()
    }

    pub(crate) fn require_selected_occupancy(
        &self,
        expected: Option<uuid::Uuid>,
    ) -> Result<(), HerdrError> {
        if expected.is_some() && expected == self.occupancy_id {
            Ok(())
        } else {
            Err(HerdrError::NativeAgentConflict(
                "The original selection's native occupancy is missing or changed; refresh and select the exact agent again.".into(),
            ))
        }
    }

    fn has_close_peer(&self, response: &Value) -> Result<bool, HerdrError> {
        let current = native_agent_witness(
            response,
            &self.pane_id,
            &NativeAgentTarget {
                workspace_id: self.workspace_id.clone(),
                tab_id: self.tab_id.clone(),
                expected_name: self.name.clone(),
            },
            self.durable_id,
        )?;
        if current != *self {
            return Err(HerdrError::NativeAgentConflict(
                "The native physical session changed; no close was sent.".into(),
            ));
        }
        let panes = response["snapshot"]["panes"]
            .as_array()
            .ok_or(HerdrError::InvalidResponse)?;
        if panes.iter().any(|pane| {
            ["workspace_id", "pane_id"]
                .into_iter()
                .any(|field| pane[field].as_str().is_none_or(str::is_empty))
        }) {
            return Err(HerdrError::InvalidResponse);
        }
        Ok(panes.iter().any(|pane| {
            pane["workspace_id"].as_str() == Some(self.workspace_id.as_str())
                && pane["pane_id"].as_str() != Some(self.pane_id.as_str())
        }))
    }

    fn require_same_agent(&self, agent: &Value, name: &str) -> Result<(), HerdrError> {
        if agent["pane_id"].as_str() != Some(self.pane_id.as_str())
            || agent["workspace_id"].as_str() != Some(self.workspace_id.as_str())
            || agent["tab_id"].as_str() != Some(self.tab_id.as_str())
            || agent["terminal_id"].as_str() != Some(self.terminal_id.as_str())
            || agent.get("agent") != Some(&self.agent)
            || agent.get("agent_session") != self.session.as_ref()
            || occupancy_uuid(agent) != self.occupancy_id
            || native_agent_name(agent) != Some(name)
            || agent["launch_pending"] == true
        {
            return Err(HerdrError::NativeAgentConflict(
                "The native agent changed. Refresh and check the selected agent before editing.".into(),
            ));
        }
        Ok(())
    }
}

fn focused_live_agent(snapshot: &Value, agents: &[AvailableAgent]) -> Option<String> {
    let pane = snapshot["focused_pane_id"].as_str()?;
    let tab = snapshot["focused_tab_id"].as_str()?;
    let workspace = snapshot["focused_workspace_id"].as_str()?;
    // The roster can include an agent whose launch is pending. A retained
    // label or pane alone is not a focused live agent.
    let mut records = snapshot["agents"].as_array()?.iter()
        .filter(|record| record["pane_id"].as_str() == Some(pane));
    let record = records.next()?;
    if records.next().is_some() || record["agent"].as_str().is_none_or(str::is_empty)
        || record["launch_pending"] == true || record["tab_id"].as_str() != Some(tab)
        || record["workspace_id"].as_str() != Some(workspace)
    {
        return None;
    }
    let mut matches = agents.iter().filter(|agent| agent.pane_id == pane);
    let agent = matches.next()?;
    (matches.next().is_none() && agent.tab_id == tab && agent.workspace_id == workspace)
        .then(|| agent.id.clone())
}

fn native_agent_name(agent: &Value) -> Option<&str> {
    [
        "name",
        "display_agent",
        "agent",
        "title",
        "terminal_title_stripped",
        "pane_id",
    ]
    .into_iter()
    .find_map(|field| agent[field].as_str().filter(|value| !value.is_empty()))
}

fn occupancy_uuid(record: &Value) -> Option<uuid::Uuid> {
    record["occupancy_id"].as_str()?.parse::<uuid::Uuid>().ok().filter(|id| !id.is_nil())
}

pub(crate) fn native_occupancy(pane: &Value, agent: &Value) -> Option<uuid::Uuid> {
    occupancy_uuid(agent).filter(|id| Some(*id) == occupancy_uuid(pane))
}

fn native_agent_witness(
    response: &Value,
    id: &str,
    target: &NativeAgentTarget,
    durable_id: uuid::Uuid,
) -> Result<NativeAgentWitness, HerdrError> {
    native_agent_witness_at(response, id, &target.workspace_id, &target.tab_id, Some(&target.expected_name), durable_id)
}

fn native_agent_witness_at(
    response: &Value,
    id: &str,
    workspace_id: &str,
    tab_id: &str,
    expected_name: Option<&str>,
    durable_id: uuid::Uuid,
) -> Result<NativeAgentWitness, HerdrError> {
    let snapshot = response
        .get("snapshot")
        .ok_or(HerdrError::InvalidResponse)?;
    let record = |collection: &str, key: &str, id: &str| {
        let records = snapshot[collection]
            .as_array()
            .ok_or(HerdrError::InvalidResponse)?;
        let mut matches = records.iter().filter(|item| item[key].as_str() == Some(id));
        let value = matches.next().ok_or(HerdrError::NativeAgentNotFound)?;
        if matches.next().is_some() {
            return Err(HerdrError::InvalidResponse);
        }
        Ok(value)
    };
    let workspace = record("workspaces", "workspace_id", workspace_id)?;
    let tab = record("tabs", "tab_id", tab_id)?;
    let pane = record("panes", "pane_id", id)?;
    let agent = record("agents", "pane_id", id)?;
    let name = native_agent_name(agent).ok_or(HerdrError::InvalidResponse)?;
    let durable = workspace["durable_id"]
        .as_str()
        .and_then(|id| uuid::Uuid::parse_str(id).ok());
    if durable != Some(durable_id)
        || workspace["identity_persisted"] != true
        || tab["workspace_id"] != workspace_id
        || pane["workspace_id"] != workspace_id
        || pane["tab_id"] != tab_id
        || agent["workspace_id"] != workspace_id
        || agent["tab_id"] != tab_id
        || expected_name.is_some_and(|expected| expected != name)
        || pane.get("agent") != agent.get("agent")
        || pane.get("terminal_id") != agent.get("terminal_id")
        || pane.get("agent_session") != agent.get("agent_session")
        || agent["launch_pending"] == true
    {
        return Err(HerdrError::NativeAgentConflict(
            "The native workspace, tab, pane or agent name changed; refresh before editing.".into(),
        ));
    }
    let witness = NativeAgentWitness {
        workspace_id: workspace_id.to_owned(),
        tab_id: tab_id.to_owned(),
        pane_id: id.to_owned(),
        name: name.to_owned(),
        terminal_id: string(agent, "terminal_id").ok_or(HerdrError::InvalidResponse)?,
        agent: Value::String(string(agent, "agent").ok_or(HerdrError::InvalidResponse)?),
        session: agent.get("agent_session").cloned(),
        durable_id,
        occupancy_id: native_occupancy(pane, agent),
    };
    witness.require_same_agent(agent, name)?;
    Ok(witness)
}

/// Every request is sent on the very socket whose peer process was witnessed.
pub(crate) struct BindingConnection {
    pub endpoint: String,
    pub incarnation: String,
    stream: BufReader<UnixStream>,
}

pub(crate) struct WorkspaceEvents {
    pub endpoint: String,
    pub incarnation: String,
    stream: BufReader<UnixStream>,
}

impl WorkspaceEvents {
    pub async fn next(&mut self) -> Result<(), HerdrError> {
        let mut line = Vec::new();
        (&mut self.stream)
            .take(1024 * 1024)
            .read_until(b'\n', &mut line)
            .await
            .map_err(|_| HerdrError::Unavailable)?;
        if line.last() != Some(&b'\n') {
            return Err(HerdrError::Unavailable);
        }
        let message: Value =
            serde_json::from_slice(&line).map_err(|_| HerdrError::InvalidResponse)?;
        if message.get("error").is_some() {
            return Err(HerdrError::BindingConflict(
                "Workspace updates stopped. Trackr is refreshing the workspace state.".into(),
            ));
        }
        if message.get("event").and_then(Value::as_str).is_none() {
            return Err(HerdrError::InvalidResponse);
        }
        Ok(())
    }
}

impl BindingConnection {
    pub async fn workspace_events(mut self) -> Result<WorkspaceEvents, HerdrError> {
        let subscriptions = [
            "workspace.created",
            "workspace.updated",
            "workspace.renamed",
            "workspace.closed",
            "workspace.moved",
            "workspace.reordered",
        ]
        .map(|kind| serde_json::json!({"type":kind}));
        let acknowledgement = self
            .request(
                "events.subscribe",
                serde_json::json!({"subscriptions":subscriptions}),
            )
            .await?;
        if acknowledgement["type"] != "subscription_started" {
            return Err(HerdrError::InvalidResponse);
        }
        Ok(WorkspaceEvents {
            endpoint: self.endpoint,
            incarnation: self.incarnation,
            stream: self.stream,
        })
    }

    pub async fn request(&mut self, method: &str, params: Value) -> Result<Value, HerdrError> {
        let id = uuid::Uuid::new_v4().to_string();
        let mut request =
            serde_json::to_vec(&serde_json::json!({"id":id,"method":method,"params":params}))
                .map_err(|_| HerdrError::InvalidResponse)?;
        request.push(b'\n');
        let cleanup_transport = matches!(method, "pane.close_if_idle" | "pane.list" | "session.snapshot");
        let transport = |stage, detail: String| if cleanup_transport {
            HerdrError::GuardTransport { method: method.into(), stage, detail }
        } else {
            HerdrError::Unavailable
        };
        timeout(CLI_TIMEOUT, async {
            self.stream
                .get_mut()
                .write_all(&request)
                .await
                .map_err(|error| transport("write", format!("{:?}: {error}", error.kind())))?;
            let mut response = Vec::new();
            (&mut self.stream)
                .take(8 * 1024 * 1024)
                .read_until(b'\n', &mut response)
                .await
                .map_err(|error| transport("read", format!("{:?}: {error}", error.kind())))?;
            if response.last() != Some(&b'\n') {
                if cleanup_transport {
                    return Err(transport("read", "connection closed before the complete response".into()));
                }
                return Err(HerdrError::InvalidResponse);
            }
            let response: Value =
                serde_json::from_slice(&response).map_err(|_| HerdrError::InvalidResponse)?;
            if response.get("id").and_then(Value::as_str) != Some(id.as_str()) {
                return Err(HerdrError::InvalidResponse);
            }
            if let Some(error) = response.get("error") {
                let code = error
                    .get("code")
                    .and_then(Value::as_str)
                    .ok_or(HerdrError::InvalidResponse)?;
                let message = error.get("message").and_then(Value::as_str).unwrap_or(code);
                if method == "pane.close_if_idle" && matches!(code, "method_not_found" | "unknown_method") {
                    return Err(HerdrError::UnsupportedMethod("pane.close_if_idle"));
                }
                if matches!(method, "agent.compare_and_mutate" | "pane.close_if_idle")
                    && matches!(code, "occupancy_conflict" | "method_not_found" | "unknown_method"
                        | "invalid_request" | "invalid_params" | "agent_not_found" | "pane_not_found")
                {
                    return Err(HerdrError::NativeAgentConflict(format!(
                        "Herdr refused guarded mutation: {code}: {message}"
                    )));
                }
                // These guards run before tab allocation / PTY submission. Never
                // infer non-delivery from an uncorrelated or contradictory reply.
                if response.get("result").is_some() {
                    return Err(HerdrError::InvalidResponse);
                }
                if matches!(code, "trackr_workspace_changed" | "trackr_native_app_required" | "trackr_launch_refused") {
                    if method == "tab.create" && params["trackr_launch_pending"] == true {
                        return Err(HerdrError::Rejected);
                    }
                    if method == "agent.start" && params["executable"].is_string() {
                        return Err(HerdrError::AgentStartRejected(format!("{code}: {message}")));
                    }
                }
                if method == "agent.start"
                    && matches!(
                        code,
                        "invalid_request"
                            | "invalid_params"
                            | "method_not_found"
                            | "unknown_method"
                            | "invalid_agent_name"
                            | "unsupported_agent_kind"
                            | "invalid_agent_argument"
                            | "invalid_agent_timeout"
                            | "agent_name_taken"
                            | "agent_pane_not_found"
                            | "agent_pane_busy"
                    )
                {
                    // These native start paths return before begin_managed_agent
                    // or PTY submission. In particular, agent_pane_unavailable
                    // also occurs AFTER submission and must remain uncertain.
                    return Err(HerdrError::AgentStartRejected(format!("{code}: {message}")));
                }
                // Only pre-mutation rejections prove that nothing changed. Native
                // persistence and internal failures can follow a live mutation.
                if matches!(
                    code,
                    "invalid_request"
                        | "invalid_params"
                        | "method_not_found"
                        | "unknown_method"
                        | "invalid_operation_id"
                        | "workspace_operation_conflict"
                        | "workspace_not_found"
                ) {
                    return Err(HerdrError::Rejected);
                }
                return Err(HerdrError::OperationUncertain(format!("{code}: {message}")));
            }
            response
                .get("result")
                .filter(|v| v.is_object())
                .cloned()
                .ok_or(HerdrError::InvalidResponse)
        })
        .await
        .map_err(|_| HerdrError::Timeout)?
    }
}

fn pinned_command(args: &[&str]) -> Result<(&'static str, Value), HerdrError> {
    let flag = |name| {
        args.windows(2)
            .find(|pair| pair[0] == name)
            .map(|pair| pair[1])
    };
    let params = match args {
        ["api", "snapshot"] => ("session.snapshot", serde_json::json!({})),
        ["workspace", "list"] => ("workspace.list", serde_json::json!({})),
        ["agent", "list"] => ("agent.list", serde_json::json!({})),
        ["agent", "send-keys", target, keys @ ..] => (
            "agent.send_keys",
            serde_json::json!({"target":target,"keys":keys}),
        ),
        ["pane", "list", ..] => (
            "pane.list",
            serde_json::json!({"workspace_id":flag("--workspace")}),
        ),
        ["pane", "process-info", ..] => (
            "pane.process_info",
            serde_json::json!({"pane_id":flag("--pane")}),
        ),
        ["pane", "close", id] => ("pane.close", serde_json::json!({"pane_id":id})),
        ["agent", "get", target] => ("agent.get", serde_json::json!({"target":target})),
        ["agent", "rename", target, name] => (
            "agent.rename",
            serde_json::json!({"target":target,"name":name}),
        ),
        ["agent", "start", name, ..] => {
            let extra = args
                .iter()
                .position(|arg| *arg == "--")
                .map(|i| &args[i + 1..])
                .unwrap_or(&[]);
            let timeout_ms = flag("--timeout")
                .map(str::parse::<u64>)
                .transpose()
                .map_err(|_| HerdrError::InvalidResponse)?;
            ("agent.start", serde_json::json!({"name":name,"kind":flag("--kind"),"pane_id":flag("--pane"),"args":extra,"timeout_ms":timeout_ms}))
        }
        ["tab", "create", ..] => {
            let mut environment = serde_json::Map::new();
            for pair in args.windows(2).filter(|pair| pair[0] == "--env") {
                let (key, value) = pair[1].split_once('=').ok_or(HerdrError::InvalidResponse)?;
                environment.insert(key.to_owned(), Value::String(value.to_owned()));
            }
            ("tab.create", serde_json::json!({"workspace_id":flag("--workspace"),"cwd":flag("--cwd"),
                "label":flag("--label"),"focus":false,"env":environment}))
        }
        _ => return Err(HerdrError::InvalidResponse),
    };
    Ok(params)
}

// OMP 18.22 draws a right-aligned, italic label after a highlighted shortcut
// in an otherwise empty editor. Neither the label alone nor arbitrary styled
// text is proof of emptiness. Unknown placeholders remain inadmissible.
fn omp_display_empty(output: &str) -> bool {
    let mut plain = String::new();
    for raw in output.lines().rev() {
        plain.clear();
        let mut text = raw;
        while let Some((prefix, escape)) = text.split_once('\x1b') {
            plain.push_str(prefix);
            let Some((params, rest)) = escape.strip_prefix('[').and_then(|s| s.split_once('m')) else {
                return false;
            };
            if !params.bytes().all(|c| c.is_ascii_digit() || c == b';') { return false; }
            text = rest;
        }
        plain.push_str(text);
        let line = plain.trim_end();
        if let Some(draft) = line.strip_prefix("╰─") {
            let draft = draft.trim_start();
            return draft.is_empty() || draft.split_once(' ').is_some_and(|(_, label)| {
                omp_hint_label(label) && omp_hint_is_italic(raw, label)
            });
        }
        if line.starts_with(char::is_whitespace) || line.starts_with(['╭', '╰', '│', '┌', '└', '┐', '┘', '├', '┤', '─', '❯']) {
            return false;
        }
    }
    false
}

fn omp_hint_label(label: &str) -> bool {
    let agents = label.strip_prefix("to see ").and_then(|suffix| suffix.split_once(' '));
    label == "to change thinking effort" || agents.is_some_and(|(n, noun)| {
        n.parse::<usize>().is_ok_and(|n| n > 0 && noun == if n == 1 { "running agent" } else { "running agents" })
    })
}

fn omp_hint_is_italic(line: &str, label: &str) -> bool {
    let Some(prefix) = line.trim_end_matches("\x1b[0m").strip_suffix(label) else {
        return false;
    };
    let Some((_, mut style)) = prefix.rsplit_once("\x1b[3m") else {
        return false;
    };
    // Herdr emits each attribute as a separate SGR. Only colour sequences
    // may intervene; a reset, ordinary draft text or cursor motion rejects.
    while !style.is_empty() {
        let Some((colour, rest)) = style.strip_prefix("\x1b[").and_then(|s| s.split_once('m')) else {
            return false;
        };
        let mut params = colour.split(';');
        match (params.next(), params.next()) {
            (Some("38" | "48"), Some(kind @ ("2" | "5"))) => {
                let mut count = 0;
                for value in params {
                    if value.parse::<u8>().is_err() { return false; }
                    count += 1;
                }
                if count != if kind == "2" { 3 } else { 1 } { return false; }
            }
            (Some(code), None) if code.parse::<u8>().is_ok_and(|v| matches!(v, 30..=37 | 40..=47 | 90..=97 | 100..=107)) => {}
            _ => return false,
        }
        style = rest;
    }
    true
}

pub(crate) fn omp_prompt_matches(output: &[u8], expected: &str) -> bool {
    let Ok(text) = std::str::from_utf8(output) else {
        return false;
    };
    // Native extensions render status rows below the editor. Skip those,
    // then match only its exact draft, including wrapped continuation rows.
    let mut remaining = expected;
    let mut continuation = false;
    for line in text.lines().rev().map(str::trim_end) {
        if line.is_empty() {
            continue;
        }
        if let Some(draft) = line.strip_prefix("╰─") {
            return draft.trim_start() == remaining.trim_end();
        }
        if line.starts_with(char::is_whitespace) {
            let Some(prefix) = remaining.trim_end().strip_suffix(line.trim_start()) else {
                return false;
            };
            remaining = prefix;
            continuation = true;
        } else if continuation
            || line.starts_with(['╭', '╰', '│', '┌', '└', '┐', '┘', '├', '┤', '─', '❯'])
        {
            return false;
        }
    }
    false
}

fn workspace(item: &Value, endpoint: &str, incarnation: &str) -> Option<AvailableSpace> {
    if crate::workspace_receipt::owns_workspace(item, endpoint, incarnation) {
        return None;
    }
    Some(AvailableSpace {
        id: string(item, "workspace_id")?,
        name: string(item, "label")?,
        endpoint: endpoint.into(),
        server_incarnation: incarnation.into(),
        native_durable_id: item["durable_id"].as_str()
            .filter(|_| item["identity_persisted"] == true)
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .filter(|id| !id.is_nil()),
    })
}

fn string(item: &Value, field: &str) -> Option<String> {
    item.get(field)?
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn first_string(item: &Value, fields: &[&str]) -> Option<String> {
    fields.iter().find_map(|field| string(item, field))
}

fn path(value: &Path) -> Result<&str, HerdrError> {
    value.to_str().ok_or(HerdrError::InvalidWorkdir)
}

pub fn validate_name(name: String) -> Result<String, ValidationError> {
    let name = name.trim().to_owned();
    if name.is_empty() || name.chars().count() > 100 {
        Err(ValidationError::new("Enter a name between 1 and 100 characters long."))
    } else {
        Ok(name)
    }
}

pub const AGENT_NAME_ERROR: &str = "Agent names must contain 1..=512 characters, with no leading/trailing whitespace or control characters.";

pub fn valid_agent_name(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && name.chars().count() <= 512
        && !name.chars().any(char::is_control)
}

pub fn validate_agent_name(name: String) -> Result<String, ValidationError> {
    if valid_agent_name(&name) {
        Ok(name)
    } else {
        Err(ValidationError::new(AGENT_NAME_ERROR))
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn readback_on_broken_connection_preserves_write_stage() {
        let (stream, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        stream.set_nonblocking(true).unwrap();
        drop(peer);
        let mut connection = BindingConnection {
            endpoint: "fixture".into(),
            incarnation: "fixture".into(),
            stream: BufReader::new(UnixStream::from_std(stream).unwrap()),
        };
        let error = connection.request("pane.list", serde_json::json!({})).await.unwrap_err();
        assert!(matches!(error, HerdrError::GuardTransport { stage: "write", ref detail, .. }
            if detail.contains("BrokenPipe")), "{error}");
    }

    use super::{BindingConnection, BufReader, HerdrError, UnixStream, omp_display_empty, omp_prompt_matches};

    #[test]
    fn context_witness_survives_rename_but_not_replacement_or_move() {
        use super::{native_agent_witness, native_agent_witness_at};
        use crate::types::NativeAgentTarget;
        use serde_json::json;
        let durable = uuid::Uuid::new_v4();
        let occupancy = uuid::Uuid::new_v4();
        let target = NativeAgentTarget { workspace_id: "w".into(), tab_id: "t".into(), expected_name: "Before".into() };
        let pane = json!({"pane_id":"p", "terminal_id":"term", "tab_id":"t", "workspace_id":"w",
            "agent":"omp", "name":"Before", "occupancy_id":occupancy, "agent_session":{"value":"/owned.jsonl"}});
        let mut snapshot = json!({"snapshot":{
            "workspaces":[{"workspace_id":"w","durable_id":durable,"identity_persisted":true}],
            "tabs":[{"tab_id":"t","workspace_id":"w"}],
            "panes":[pane], "agents":[pane]
        }});
        assert!(native_agent_witness(&snapshot, "p", &target, durable).is_ok());
        snapshot["snapshot"]["agents"][0]["name"] = json!("After");
        let inspect = |snapshot: &serde_json::Value| native_agent_witness_at(snapshot, "p", "w", "t", None, durable);
        assert!(native_agent_witness(&snapshot, "p", &target, durable).is_err());
        let renamed = inspect(&snapshot).unwrap();
        assert_eq!(renamed.session_file(), Some("/owned.jsonl"));
        assert!(renamed.require_selected_occupancy(Some(occupancy)).is_ok());
        let replacement = json!(uuid::Uuid::new_v4());
        snapshot["snapshot"]["agents"][0]["occupancy_id"] = replacement.clone();
        snapshot["snapshot"]["panes"][0]["occupancy_id"] = replacement;
        assert!(inspect(&snapshot).unwrap().require_selected_occupancy(Some(occupancy)).is_err());
        snapshot["snapshot"]["agents"][0]["tab_id"] = json!("other");
        assert!(inspect(&snapshot).is_err());
    }

    #[test]
    fn native_lifecycle_commands_wait_for_an_empty_composer() {
        let hint = "╰─         ⇧⇥ \x1b[3m\x1b[38;2;107;114;128mto change thinking effort\x1b[0m";
        assert!(omp_display_empty(hint));
        assert!(!omp_display_empty(&format!("{hint}\n❯ completion")));
        assert!(omp_display_empty("\x1b[36m╰─ \x1b[0m\nAgent connected"));
        // A typed copy, or italic elsewhere on the row, is still user input.
        assert!(!omp_display_empty("╰─ ⇧⇥ to change thinking effort"));
        assert!(!omp_display_empty("╰─ \x1b[3m⇧⇥\x1b[0m to change thinking effort"));
        assert!(omp_prompt_matches(
            "π > Model > workspace\n╰─   \n\n".as_bytes(),
            ""
        ));
        assert!(omp_prompt_matches(
            "π > Model > workspace\n╰─\nExtension status: connected\n".as_bytes(),
            ""
        ));
        assert!(!omp_prompt_matches(
            "π > Model > workspace\n╰─ draft\n\n".as_bytes(),
            ""
        ));
        assert!(!omp_prompt_matches(
            "π > Model > workspace\n╰─ draft\n   ╰─\n".as_bytes(),
            ""
        ));
        assert!(!omp_prompt_matches(
            "π > Model > workspace\n╰─\n   draft\nExtension status: connected\n".as_bytes(),
            ""
        ));
        assert!(!omp_prompt_matches(
            "╰─\n╭─ Models ─╮\n│ Search  │\n╰─────────╯\n".as_bytes(),
            ""
        ));
        assert!(!omp_prompt_matches(b"", ""));
    }

    #[tokio::test]
    async fn pinned_agent_start_waits_for_confirmed_native_readiness() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let directory = tempfile::tempdir().unwrap();
        let endpoint = directory.path().join("herdr.sock");
        let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
        let server = tokio::spawn(async move {
            for pending in [true, false] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                if !pending {
                    assert_eq!(request["method"], "agent.wait");
                    assert_eq!(request["params"]["target"], "w1:p2");
                }
                let agent = if pending {
                    serde_json::json!({"name":"owned","pane_id":"w1:p2","launch_pending":true,"agent_status":"unknown"})
                } else {
                    serde_json::json!({"name":"owned","pane_id":"w1:p2","agent":"omp","interactive_ready":true,"agent_status":"idle"})
                };
                let response = serde_json::json!({"id":request["id"],"result":{"agent":agent}});
                stream
                    .get_mut()
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let incarnation = crate::process::ProcessIdentity::read(std::process::id())
            .unwrap()
            .incarnation()
            .unwrap();
        let herdr = super::Herdr::new(directory.path().into())
            .pinned(endpoint.to_str().unwrap().into(), incarnation);
        let result = herdr
            .command(&[
                "agent",
                "start",
                "owned",
                "--kind",
                "omp",
                "--pane",
                "w1:p2",
                "--timeout",
                "30000",
            ])
            .await
            .unwrap();
        assert_eq!(result["agent"]["agent"], "omp");
        assert_eq!(result["agent"]["interactive_ready"], true);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn pending_tab_focus_loss_is_definitive_only_before_mutation() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        for (code, wrong_id, definitive) in [
            ("trackr_workspace_changed", false, true),
            ("trackr_native_app_required", false, true),
            ("trackr_workspace_changed", true, false),
            ("internal_error", false, false),
            ("lost_reply", false, false),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let endpoint = directory.path().join("herdr.sock");
            let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
            let server = tokio::spawn(async move {
                for _ in 0..2 {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if code == "lost_reply" { continue; }
                    let id = if wrong_id { serde_json::json!("unrelated") } else { request["id"].clone() };
                    let response = serde_json::json!({"id":id,"error":{"code":code,"message":"focus changed"}});
                    stream.get_mut().write_all(format!("{response}\n").as_bytes()).await.unwrap();
                }
            });
            let birth = crate::process::ProcessIdentity::read(std::process::id()).unwrap().incarnation().unwrap();
            let herdr = super::Herdr::new(directory.path().into()).pinned(endpoint.to_str().unwrap().into(), birth);
            let tab = herdr.create_pending_tab(&["tab","create","--workspace","w1"], uuid::Uuid::new_v4()).await;
            assert_eq!(matches!(tab, Err(super::HerdrError::Rejected)), definitive, "{tab:?}");
            let start = herdr.command_with_launch_wait(&["agent","start","test","--pane","p1"],
                None, Some(std::path::Path::new("/bin/omp"))).await;
            assert_eq!(matches!(start, Err(super::HerdrError::AgentStartRejected(_))), definitive, "{start:?}");
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn only_correlated_prelaunch_rejections_prove_no_agent_started() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        // Unavailable can be reported after PTY submission. A failed wait can
        // follow accepted startup. Neither is equivalent to a name collision.
        for (code, accepted, wrong_id, definitive) in [
            ("agent_name_taken", false, false, true),
            ("agent_pane_unavailable", false, false, false),
            ("agent_start_input_failed", false, false, false),
            ("internal_error", false, false, false),
            ("agent_name_taken", true, false, false),
            ("agent_name_taken", false, true, false),
            ("lost_reply", false, false, false),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let endpoint = directory.path().join("herdr.sock");
            let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
            let server = tokio::spawn(async move {
                for index in 0..=usize::from(accepted) {
                    let pending = accepted && index == 0;
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                    assert_eq!(
                        request["method"],
                        if accepted && !pending {
                            "agent.wait"
                        } else {
                            "agent.start"
                        }
                    );
                    if code == "lost_reply" {
                        return;
                    }
                    let response = if pending {
                        serde_json::json!({"id":request["id"],"result":{"agent":{
                            "name":"owned","pane_id":"w1:p2","launch_pending":true,
                        }}})
                    } else {
                        serde_json::json!({
                            "id":if wrong_id { serde_json::json!("unrelated-request") } else { request["id"].clone() },
                            "error":{"code":code,"message":"native rejection"},
                        })
                    };
                    stream
                        .get_mut()
                        .write_all(format!("{response}\n").as_bytes())
                        .await
                        .unwrap();
                }
            });
            let incarnation = crate::process::ProcessIdentity::read(std::process::id())
                .unwrap()
                .incarnation()
                .unwrap();
            let herdr = super::Herdr::new(directory.path().into())
                .pinned(endpoint.to_str().unwrap().into(), incarnation);
            let error = herdr
                .command(&[
                    "agent",
                    "start",
                    "owned",
                    "--kind",
                    "omp",
                    "--pane",
                    "w1:p2",
                    "--timeout",
                    "30000",
                ])
                .await
                .unwrap_err();
            assert_eq!(
                matches!(error, super::HerdrError::AgentStartRejected(_)),
                definitive,
                "{code}, accepted={accepted}, wrong_id={wrong_id}: {error}"
            );
            if !definitive {
                assert!(matches!(
                    error,
                    super::HerdrError::OperationUncertain(_) | super::HerdrError::InvalidResponse
                ));
            }
            server.await.unwrap();
        }
    }
}
