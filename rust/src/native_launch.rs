//! Native creation is a private request from the bound Herdr server, never a
//! pane grant. The request chooses neither a project, an executable nor a model.
use std::{os::unix::fs::PermissionsExt, path::{Path, PathBuf}, sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use tokio::{io::AsyncWriteExt, net::UnixStream};
use uuid::Uuid;

use crate::{api::AppState, executor::inspection, herdr::Herdr, inspection::LocalEditorSocket, process::ProcessIdentity, types::{CreateManagedAgent, Project}};

pub(crate) const SOCKET: &str = "TRACKR_OPERATOR_SOCKET";
pub(crate) const MODEL: &str = "TRACKR_NATIVE_LAUNCH_MODEL";
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request { op: Operation, source_socket: String, persistent_workspace_id: Uuid }
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Operation { LaunchOmp }

pub(crate) struct Launch {
    pub project: Project,
    pub executable: PathBuf,
    pub editor: Arc<LocalEditorSocket>,
}

impl Launch {
    // A workspace switch while the catalog or shell starts is not a new
    // destination. Only wait on reads; Herdr still checks each mutation.
    pub(crate) async fn wait_for_focus(&self, source: &Herdr) -> Result<(), String> {
        let binding = &self.project.workspace_binding;
        let workspace = binding.workspace_id.as_deref().ok_or("Missing launch workspace")?;
        let durable = binding.durable_id.ok_or("Missing persistent launch workspace")?;
        let wait = async {
            loop {
                let rows = source.workspaces().await.map_err(|e| e.to_string())?;
                let row = rows.iter().find(|w| w["workspace_id"] == workspace)
                    .filter(|w| w["identity_persisted"] == true
                        && w["durable_id"].as_str().and_then(|s| s.parse::<Uuid>().ok()) == Some(durable))
                    .ok_or("The original OMP workspace changed. No other workspace was selected.")?;
                if row["focused"] == true { return Ok(()); }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), wait).await
            .map_err(|_| "Return to the original Herdr workspace and keep it active until OMP opens.")?
    }
}

fn executable(source: &Herdr) -> Result<PathBuf> {
    let key = if source.is_private_editor() { "TRACKR_PRIVATE_OMP_BIN" } else { "TRACKR_OMP_BIN" };
    let path = PathBuf::from(std::env::var_os(key).with_context(|| format!("Missing {key}"))?);
    ensure!(path.is_absolute(), "Native launch requires an absolute OMP executable");
    let canonical = path.canonicalize().context("Native OMP executable is unavailable")?;
    let m = canonical.metadata()?;
    ensure!(m.is_file() && m.permissions().mode() & 0o111 != 0 && canonical.to_str().is_some(), "Invalid native OMP executable");
    Ok(canonical)
}

async fn authenticated_source(backend: &Herdr, requested: &str, peer: &ProcessIdentity) -> Result<Herdr> {
    // Never open a client-supplied address. In single mode for_endpoint()
    // returns the configured source and resolution proceeds via Herdr status.
    let source = backend.for_endpoint(requested)?;
    ensure!(source.accepts_new_workspaces(), "Legacy source cannot create editable OMP sessions");
    let conn = source.binding_connection().await?;
    ensure!(conn.endpoint == requested && Some(&conn.incarnation) == peer.incarnation().as_ref()
        && peer.alive(), "Launch peer is not the bound native server");
    Ok(source.pinned(conn.endpoint, conn.incarnation))
}

/// SO_PEERCRED supplies a numeric PID. A request can have sat in the accept
/// backlog while that PID exited and was recycled. Check the original peer
/// pidfd *after* sampling /proc so we never attribute an old frame to a new
/// Herdr. Unsupported Linux kernels refuse native admission.
fn launch_peer(stream: &UnixStream) -> Result<ProcessIdentity> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    const SO_PEERPIDFD: libc::c_int = 77; // linux/asm-generic/socket.h
    let credentials = stream.peer_cred()?;
    ensure!(credentials.uid() == unsafe { libc::geteuid() }, "Foreign launch peer");
    let pid = credentials.pid().and_then(|n| u32::try_from(n).ok()).context("Unknown launch peer")?;
    let mut raw: libc::c_int = -1;
    let mut len = std::mem::size_of_val(&raw) as libc::socklen_t;
    // SAFETY: getsockopt receives a correctly sized writable c_int. On success
    // the kernel transfers one newly opened pidfd to the caller.
    let rc = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, SO_PEERPIDFD,
        (&mut raw as *mut libc::c_int).cast(), &mut len) };
    ensure!(rc == 0 && raw >= 0, "Cannot verify original launch process");
    let descriptor = unsafe { OwnedFd::from_raw_fd(raw) };
    ensure!(len as usize == std::mem::size_of_val(&raw), "Invalid launch pidfd");
    let process = ProcessIdentity::read(pid).context("Unknown launch process")?;
    let mut poll = libc::pollfd { fd: descriptor.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    ensure!(unsafe { libc::poll(&mut poll, 1, 0) } == 0, "Original launch process is no longer live");
    Ok(process)
}

async fn admit(state: &AppState, editor: Arc<LocalEditorSocket>, stream: &mut UnixStream) -> Result<()> {
    let peer = launch_peer(stream)?;
    let bytes = tokio::time::timeout(Duration::from_secs(2), inspection::frame(stream, 4096)).await?
        .map_err(|_| anyhow::anyhow!("Invalid launch frame"))?;
    let Request { op: Operation::LaunchOmp, source_socket, persistent_workspace_id } = serde_json::from_slice(&bytes)?;
    ensure!(!persistent_workspace_id.is_nil() && Path::new(&source_socket).is_absolute(), "Missing native workspace identity");
    let pinned = authenticated_source(&state.herdr, &source_socket, &peer).await?;
    let executable = executable(&pinned)?;
    let model = std::env::var(MODEL).context("No native OMP model is configured")?;
    ensure!(editor.available(), "Private editor socket is unavailable");
    let project = {
        let _operation = state.workspace_operations.lock().await;
        crate::project_binding::native_launch_project(&state.database, &pinned, persistent_workspace_id).await?
    };
    let actor = state.queue.for_project(project.id)?;
    let create = CreateManagedAgent { name: format!("OMP-{}", Uuid::new_v4().simple()), model, color: "#398597".into() };
    actor.create_native_agent(create, pinned, Launch { project, executable, editor }, state.inspection_executor.clone()).await?;
    Ok(())
}

pub(crate) struct Broker {
    socket: crate::inspection::BoundSocket,
    editor: Arc<LocalEditorSocket>,
}

impl Broker {
    /// Bind before starting watchers or admitting work. A requested broker
    /// with a missing editor or an occupied socket is not an optional feature.
    pub(crate) fn bind(editor: Option<LocalEditorSocket>) -> Result<Option<Self>> {
        let Some(path) = std::env::var_os(SOCKET) else {
            ensure!(!matches!(crate::native_sources::Authority::installation(), crate::native_sources::Authority::Normal(_)),
                "Missing normal native launch broker");
            return Ok(None);
        };
        let editor = editor.filter(LocalEditorSocket::available).context("Native launch requires this backend's trusted-local editor")?;
        let socket = crate::inspection::BoundSocket::trusted_local(Path::new(&path))
            .context("Cannot bind private native launch broker")?;
        Ok(Some(Self { socket, editor: Arc::new(editor) }))
    }

    pub(crate) fn serve(self, state: AppState) {
        tokio::spawn(async move {
            // Keep the listener, inode guard and pinned parent together. Dropping
            // separate locals can close the procfd before the guard can unlink.
            let broker = self;
            // Serial admission: one physical invocation, at most one owner. Never
            // retry on a dropped reply or abandon a dispatched runtime acquisition.
            while let Ok(mut stream) = broker.socket.accept().await {
                let reply = match admit(&state, broker.editor.clone(), &mut stream).await {
                    Ok(()) => serde_json::json!({"ok":true}),
                    Err(e) => serde_json::json!({"ok":false,"error":e.to_string()}),
                };
                let _ = tokio::time::timeout(Duration::from_secs(1), stream.write_all(format!("{reply}\n").as_bytes())).await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn native_launch_reads_socket_peer_not_request_identity() {
        let (socket, _peer) = UnixStream::pair().unwrap();
        assert_eq!(launch_peer(&socket).unwrap(), ProcessIdentity::read(std::process::id()).unwrap());
    }

    #[tokio::test]
    async fn native_launch_authenticates_kernel_peer_and_backend_resolved_socket() {
        let server = crate::project_binding::tests::Server::start(false);
        let endpoint = server.directory().join("herdr.sock");
        let endpoint = endpoint.to_str().unwrap();
        let peer = ProcessIdentity::read(std::process::id()).unwrap();
        let other = ProcessIdentity::read(unsafe { libc::getppid() } as u32).unwrap();
        assert!(authenticated_source(&server.herdr, endpoint, &peer).await.is_ok());
        assert!(authenticated_source(&server.herdr, endpoint, &other).await.is_err());
        assert!(authenticated_source(&server.herdr, "/another/server.sock", &peer).await.is_err());
        assert_eq!(server.native_tab_creations().await, 0);
    }

    #[test]
    fn native_wire_cannot_specify_a_pane_owner_model_or_executable() {
        let base = serde_json::json!({"op":"launch_omp","source_socket":"/private/native.sock","persistent_workspace_id":Uuid::new_v4()});
        assert!(serde_json::from_value::<Request>(base.clone()).is_ok());
        for key in ["project_id", "pane_id", "owner", "grant", "model", "executable"] {
            let mut body = base.clone(); body[key] = "forged".into();
            assert!(serde_json::from_value::<Request>(body).is_err());
        }
        let mut wrong = base; wrong["op"] = "adopt_pane".into();
        assert!(serde_json::from_value::<Request>(wrong).is_err());
    }
}
