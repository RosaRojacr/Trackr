//! OS-delivered reader credentials. No secret-bearing type implements Debug;
//! neither transport errors nor invalid response bodies are reflected to a caller.
use std::{
    ffi::OsStr,
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    os::{fd::AsRawFd, unix::{fs::{FileTypeExt, MetadataExt, OpenOptionsExt}, net::UnixStream}},
    path::{Component, Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::inspection::{ContextOwner, ContextReport, draft::{ContextDraft, DraftChange, DraftSlot}};
use crate::inspection::owner::{OPERATOR_REPLY_LIMIT, Operation, OwnerDocument, OwnerRequest, valid_id};

const FILE_LIMIT: u64 = 16 * 1024;
// Two full published bodies plus metadata, including worst-case JSON escaping.
const REPORT_LIMIT: u64 = 1024 * 1024;
const DRAFT_LIMIT: u64 = 256 * 1024;
const TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, thiserror::Error)]
#[error("Context draft authorization refused")]
pub struct DraftAuthorizationRefused;

// Walk relative to open directory handles so that a rename cannot substitute
// another parent between permission verification and the final open/connect.
fn pinned_parent(path: &Path) -> Result<(File, &OsStr)> {
    let mut parts = path.components();
    ensure!(parts.next() == Some(Component::RootDir), "An absolute path is required");
    let Some(Component::Normal(name)) = parts.next_back() else { anyhow::bail!("Missing filename") };
    let mut dir = File::open("/")?;
    for part in parts {
        let Component::Normal(part) = part else { anyhow::bail!("Parent traversal is not allowed") };
        dir = OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(at(&dir, part)).context("Cannot open trusted directory without following symlinks")?;
    }
    Ok((dir, name))
}

fn at(dir: &File, name: &OsStr) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd())).join(name)
}

/// Open a native inode without following a symlink in any component.
pub(crate) fn open_native_file(path: &Path, flags: i32) -> Result<File> {
    let (dir, name) = pinned_parent(path)?;
    Ok(OpenOptions::new().read(true).custom_flags(flags | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(at(&dir, name))?)
}

pub(crate) const TRUSTED_LOCAL_SOCKET: &str = "TRACKR_CONTEXT_TRUSTED_LOCAL_SOCKET";

/// Keep the returned directory open while using its procfd-relative socket path.
pub(crate) fn trusted_local_target(socket: &Path) -> Result<(File, PathBuf)> {
    let (dir, name) = pinned_parent(socket)?;
    let uid = unsafe { libc::geteuid() };
    let meta = dir.metadata()?;
    ensure!(uid != 0 && meta.uid() == uid && meta.mode() & 0o7777 == 0o700,
        "Trusted-local Context requires a non-root account and its own 0700 directory");
    let canonical = std::fs::canonicalize(socket.parent().context("Missing socket directory")?)?.join(name);
    ensure!(canonical.as_os_str() == socket.as_os_str(), "Trusted-local Context requires a canonical socket path");
    let path = at(&dir, name);
    Ok((dir, path))
}

fn private_file_target(path: &Path) -> Result<(File, &OsStr)> {
    let (dir, name) = pinned_parent(path)?;
    let meta = dir.metadata()?;
    // SAFETY: geteuid takes no arguments.
    ensure!(meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
        "Grant directory must be private to the current account (0700)");
    Ok((dir, name))
}

pub(crate) fn origin(value: &str) -> Result<String> {
    let url = reqwest::Url::parse(value).map_err(|_| anyhow!("Invalid reader API origin"))?;
    ensure!(url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
        && url.username().is_empty() && url.password().is_none() && url.query().is_none()
        && url.fragment().is_none() && url.path() == "/", "Reader API requires a numeric loopback HTTP origin");
    Ok(url.origin().ascii_serialization())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrivateGrant {
    pub project_id: Uuid,
    pub task_id: Uuid,
    pub owner: ContextOwner,
    api_url: String,
    grant: String,
}

impl PrivateGrant {
    pub fn load(path: &Path) -> Result<Self> {
        let (dir, name) = private_file_target(path)?;
        let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(at(&dir, name)).context("Cannot open private reader grant")?;
        let meta = file.metadata()?;
        ensure!(meta.is_file() && meta.nlink() == 1 && meta.uid() == dir.metadata()?.uid()
            && meta.mode() & 0o077 == 0 && meta.len() <= FILE_LIMIT, "Reader grant must be a private owned regular file");
        let mut bytes = Vec::new();
        file.take(FILE_LIMIT + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 <= FILE_LIMIT, "Reader grant file too large");
        let grant: Self = serde_json::from_slice(&bytes).map_err(|_| anyhow!("Invalid private reader grant"))?;
        grant.validate()?;
        Ok(grant)
    }

    fn validate(&self) -> Result<()> {
        origin(&self.api_url)?;
        ensure!(self.grant.len() == 64 && self.grant.bytes().all(|b| b.is_ascii_hexdigit()), "Invalid private reader grant");
        Ok(())
    }

    fn endpoint(&self, api_url: &str, project: Uuid, task: Uuid, owner: &ContextOwner, resource: &str) -> Result<String> {
        let pinned = origin(&self.api_url)?;
        ensure!(origin(api_url)? == pinned && self.project_id == project && self.task_id == task && &self.owner == owner,
            "Reader grant does not match requested origin, project, task and owner");
        Ok(format!("{pinned}/api/tasks/{task}/{resource}?project_id={project}"))
    }

    pub fn read_blocking(&self, api_url: &str, project: Uuid, task: Uuid, owner: &ContextOwner) -> Result<ContextReport> {
        let endpoint = self.endpoint(api_url, project, task, owner, "context")?;
        let client = reqwest::blocking::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never()).timeout(TIMEOUT).build()?;
        let response = client.post(endpoint).json(&self.body()).send().map_err(|_| anyhow!("Context read transport failed"))?;
        ensure!(response.status() == reqwest::StatusCode::OK, "Context read refused ({})", response.status().as_u16());
        let mut bytes = Vec::new();
        response.take(REPORT_LIMIT + 1).read_to_end(&mut bytes).map_err(|_| anyhow!("Context read interrupted"))?;
        self.report(&bytes)
    }

    // The only caller is the stdio server, whose client disables proxies,
    // redirects and retries. Never use a client supplied by a tool request.
    pub(crate) async fn read_mcp(&self, client: &reqwest::Client, api_url: &str, project: Uuid, task: Uuid, owner: &ContextOwner) -> Result<ContextReport> {
        let endpoint = self.endpoint(api_url, project, task, owner, "context")?;
        let mut response = client.post(endpoint).timeout(TIMEOUT).json(&self.body()).send().await
            .map_err(|_| anyhow!("Context read transport failed"))?;
        ensure!(response.status() == reqwest::StatusCode::OK, "Context read refused ({})", response.status().as_u16());
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| anyhow!("Context read interrupted"))? {
            ensure!(bytes.len() + chunk.len() <= REPORT_LIMIT as usize, "Context report too large");
            bytes.extend_from_slice(&chunk);
        }
        self.report(&bytes)
    }

    /// Reopen without sampling the live agent or creating a working copy.
    pub fn open_draft_blocking(&self, api_url: &str, project: Uuid, task: Uuid, owner: &ContextOwner) -> Result<DraftSlot> {
        let slot: DraftSlot = self.draft_blocking(api_url, project, task, owner, None)?;
        self.check_draft(slot.draft.as_ref())?;
        Ok(slot)
    }

    /// Start or commit a working-copy edit explicitly. Never retries a save.
    pub fn save_draft_blocking(&self, api_url: &str, project: Uuid, task: Uuid, owner: &ContextOwner, change: &DraftChange) -> Result<ContextDraft> {
        let draft = self.draft_blocking(api_url, project, task, owner, Some(change))?;
        self.check_draft(Some(&draft))?;
        Ok(draft)
    }

    fn draft_blocking<T: serde::de::DeserializeOwned>(&self, api_url: &str, project: Uuid, task: Uuid, owner: &ContextOwner, change: Option<&DraftChange>) -> Result<T> {
        let endpoint = self.endpoint(api_url, project, task, owner, "context-draft")
            .map_err(|_| DraftAuthorizationRefused)?;
        let client = reqwest::blocking::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never()).timeout(TIMEOUT).build()?;
        let method = if change.is_some() { reqwest::Method::PUT } else { reqwest::Method::POST };
        let response = client.request(method, endpoint).json(&DraftBody { owner, grant: &self.grant, change })
            .send().map_err(|_| anyhow!("Context draft transport unconfirmed; reopen before another save"))?;
        if response.status() == reqwest::StatusCode::FORBIDDEN { anyhow::bail!(DraftAuthorizationRefused); }
        ensure!(response.status() == reqwest::StatusCode::OK, "Context draft refused ({})", response.status().as_u16());
        let mut bytes = Vec::new();
        response.take(DRAFT_LIMIT + 1).read_to_end(&mut bytes)
            .map_err(|_| anyhow!("Context draft transport unconfirmed; reopen before another save"))?;
        decode_draft(&bytes)
    }

    pub(crate) async fn draft_mcp(&self, client: &reqwest::Client, api_url: &str,
        project: Uuid, task: Uuid, owner: &ContextOwner, change: Option<&DraftChange>) -> Result<serde_json::Value> {
        let endpoint = self.endpoint(api_url, project, task, owner, "context-draft")?;
        let method = if change.is_some() { reqwest::Method::PUT } else { reqwest::Method::POST };
        let mut response = client.request(method, endpoint).timeout(TIMEOUT)
            .json(&DraftBody { owner, grant: &self.grant, change }).send().await
            .map_err(|_| anyhow!("Context draft transport unconfirmed; reopen before another save"))?;
        ensure!(response.status() == reqwest::StatusCode::OK, "Context draft refused ({})", response.status().as_u16());
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| anyhow!("Context draft transport unconfirmed; reopen before another save"))? {
            ensure!(bytes.len() + chunk.len() <= DRAFT_LIMIT as usize, "Context draft response too large");
            bytes.extend_from_slice(&chunk);
        }
        if change.is_some() {
            let draft = decode_draft(&bytes)?;
            self.check_draft(Some(&draft))?;
            Ok(serde_json::to_value(draft)?)
        } else {
            let slot: DraftSlot = decode_draft(&bytes)?;
            self.check_draft(slot.draft.as_ref())?;
            Ok(serde_json::to_value(slot)?)
        }
    }

    fn check_draft(&self, draft: Option<&ContextDraft>) -> Result<()> {
        ensure!(draft.is_none_or(|d| d.project_id == self.project_id && d.task_id == self.task_id && d.owner == self.owner),
            "Context draft scope changed");
        Ok(())
    }

    fn body(&self) -> ReadBody<'_> { ReadBody { owner: &self.owner, grant: &self.grant } }

    fn report(&self, bytes: &[u8]) -> Result<ContextReport> {
        ensure!(bytes.len() as u64 <= REPORT_LIMIT, "Context report too large");
        let report: ContextReport = serde_json::from_slice(bytes).map_err(|_| anyhow!("Invalid context report"))?;
        ensure!(report.project_id == self.project_id && report.task_id == self.task_id && report.owner == self.owner,
            "Context report scope changed");
        Ok(report)
    }
}

fn decode_draft<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    ensure!(bytes.len() <= DRAFT_LIMIT as usize, "Context draft response too large");
    serde_json::from_slice(bytes).map_err(|_| anyhow!("Invalid context draft response"))
}

#[derive(Serialize)]
struct DraftBody<'a> {
    owner: &'a ContextOwner,
    grant: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    change: Option<&'a DraftChange>,
}

#[derive(Serialize)]
struct ReadBody<'a> { owner: &'a ContextOwner, grant: &'a str }

#[derive(Serialize)]
struct MintRequest<'a> {
    project_id: Uuid,
    task_id: Uuid,
    owner: &'a ContextOwner,
    entries: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    draft: bool,
}

// Verify the daemon at the other end, not a PID/UID asserted in the reply.
fn backend_uid(peer: &UnixStream) -> Result<u32> {
    let mut cred = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: cred is a writable buffer of exactly len bytes; it is only read
    // following successful SO_PEERCRED with the expected full structure length.
    let status = unsafe { libc::getsockopt(peer.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, cred.as_mut_ptr().cast(), &mut len) };
    ensure!(status == 0 && len as usize == std::mem::size_of::<libc::ucred>(), "Cannot verify operator socket peer");
    Ok(unsafe { cred.assume_init() }.uid)
}

fn operator_peer(socket: &Path, expected_backend_uid: u32) -> Result<UnixStream> {
    let (socket_dir, socket_name) = pinned_parent(socket)?;
    let parent_meta = socket_dir.metadata()?;
    let socket_path = at(&socket_dir, socket_name);
    let meta = socket_path.symlink_metadata()?;
    ensure!(expected_backend_uid != unsafe { libc::geteuid() } && parent_meta.uid() == expected_backend_uid
        && parent_meta.mode() & 0o022 == 0 && meta.uid() == expected_backend_uid && meta.file_type().is_socket()
        && meta.mode() & 0o007 == 0, "Untrusted operator socket or directory");
    connect_peer(&socket_path, expected_backend_uid)
}

fn trusted_local_peer(socket: &Path) -> Result<UnixStream> {
    let (_dir, path) = trusted_local_target(socket)?;
    let uid = unsafe { libc::geteuid() };
    let meta = path.symlink_metadata()?;
    ensure!(meta.file_type().is_socket() && meta.uid() == uid && meta.mode() & 0o7777 == 0o600
        && meta.nlink() == 1, "Untrusted local Context socket");
    connect_peer(&path, uid)
}

fn connect_peer(socket: &Path, expected_backend_uid: u32) -> Result<UnixStream> {
    let peer = UnixStream::connect(socket).context("Cannot reach private operator socket")?;
    ensure!(backend_uid(&peer)? == expected_backend_uid, "Operator socket peer mismatch");
    peer.set_read_timeout(Some(TIMEOUT))?;
    peer.set_write_timeout(Some(TIMEOUT))?;
    Ok(peer)
}

#[derive(Clone, Copy, Debug, Deserialize, thiserror::Error)]
#[serde(rename_all="snake_case")]
pub enum OwnerFailure {
    #[error("Agent context authorization refused")]
    Denied,
    #[error("Saved context changed; reload before saving again")]
    Conflict,
    #[error("The selected agent context is unavailable")]
    Unavailable,
    #[error("Invalid agent context change")]
    Invalid,
    #[error("Context contains protected or unsupported state, or the destination's tool definitions differ")]
    Nonportable,
    #[error("The operation's outcome is unknown; refresh before making another change")]
    Unknown,
}

fn validate_owner_document(doc: &OwnerDocument, action: &Operation) -> Result<()> {
    ensure!(doc.policy_revision <= doc.revision && doc.applied_revision.is_none_or(|r| r <= doc.policy_revision)
        && doc.authored.valid(), "Invalid authored context document or revision");
    // An absent body is never "same revision" unless this exact conditional
    // request was confirmed inside the same root authority lifetime.
    if let Operation::ReadSince { epoch, session_id, .. } = action
        && !doc.live_scope.as_ref().is_some_and(|s| s.epoch == *epoch && &s.session_id == session_id) {
        return Err(OwnerFailure::Denied.into());
    }
    match action {
        Operation::ListPresets | Operation::ListCategoryPresets => {
            let collection = action.preset_listing_directory().expect("preset listing");
            ensure!(doc.preset.is_none() && doc.presets.as_ref().is_some_and(|names|
                names.iter().all(|n| n.strip_suffix(".zip").is_some_and(crate::inspection::valid_preset_name))
                    && names.windows(2).all(|p| p[0] < p[1])), "Invalid preset listing");
            ensure!(doc.preset_directory.as_ref().is_some_and(|p| p.is_absolute() && p.file_name() == Some(OsStr::new(collection))
                && p.components().skip(1).all(|c| matches!(c, Component::Normal(_)))), "Missing or invalid broker preset directory");
        }
        Operation::SavePreset { name, .. } | Operation::LoadPreset { name, .. }
            | Operation::SaveCategoryPreset { name, .. } | Operation::LoadCategoryPreset { name, .. } =>
            ensure!(doc.preset_directory.is_none() && doc.presets.is_none() && doc.preset.as_deref().and_then(|s| s.strip_suffix(".zip")) == Some(name.as_str()), "Invalid preset receipt"),
        _ => ensure!(doc.preset.is_none() && doc.presets.is_none() && doc.preset_directory.is_none(), "Unexpected preset receipt"),
    }
    ensure!(!doc.live_unchanged || (matches!(action, Operation::ReadSince { .. }) && doc.live.is_none()),
        "Unexpected private revision confirmation");
    if let Some(s) = &doc.live_scope {
        ensure!(doc.connected == Some(true) && !s.epoch.is_nil() && valid_id(&s.session_id), "Invalid private scope");
    }
    if let Some(live) = &doc.live {
        ensure!(live.valid() && doc.live_scope.as_ref().is_some_and(|s| s.session_id == live.session_id), "Invalid private snapshot");
    }
    if let Some(observation) = &doc.request_observation {
        ensure!(action.paper_read() && doc.live.is_none() && !doc.live_unchanged
            && doc.live_scope.as_ref().is_some_and(|s| observation.valid_for(&s.session_id)), "Invalid private request observation");
    }
    if let Operation::SaveLive { session_id, stamp, .. } | Operation::EditRequestInput { session_id, stamp, .. } = action {
        ensure!(doc.live.as_ref().is_some_and(|l| &l.session_id == session_id && &l.stamp != stamp), "Invalid private save receipt");
    }
    Ok(())
}

/// Operator-only, selection-bound channel. No HTTP bearer, temporary grant file,
/// session discovery or automatic retry of a potentially committed revision.
pub fn owner_request(socket: &Path, expected_backend_uid: u32, api_url: &str, request: &OwnerRequest) -> Result<OwnerDocument> {
    send_owner_request(api_url, request, || operator_peer(socket, expected_backend_uid))
}

fn send_owner_request(api_url: &str, request: &OwnerRequest, connect: impl FnOnce() -> Result<UnixStream>) -> Result<OwnerDocument> {
    #[derive(Serialize)]
    struct Envelope<'a> {
        v: &'static str, api_url: String, projection: crate::inspection::OperatorProjection, request: &'a OwnerRequest,
        #[serde(skip_serializing_if = "Option::is_none")] preset_directory: Option<bool>,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Reply { v: String, document: Option<OwnerDocument>, error: Option<OwnerFailure> }

    let version = request.action.operator_wire();
    use crate::inspection::OperatorProjection;
    let projection = if request.action.paper_read() { OperatorProjection::RequestObservation } else { OperatorProjection::RequestInputs };
    let msg = Envelope { v: version, api_url: origin(api_url)?, projection, request,
        preset_directory: matches!(request.action, Operation::ListPresets).then_some(true) };
    let mut bytes = serde_json::to_vec(&msg)?;
    bytes.push(b'\n');
    let input_edit = matches!(request.action, Operation::EditRequestInput { .. });
    let limit = if input_edit { crate::inspection::INPUT_EDIT_FRAME - 1 } else { 64 * 1024 };
    ensure!(bytes.len() <= limit, "Agent context request exceeds the operator frame limit");
    let mut peer = connect()?;
    let mutation = !request.action.paper_read() && request.action.preset_listing_directory().is_none();
    if request.action.is_preset() { peer.set_read_timeout(Some(std::time::Duration::from_secs(30)))?; }
    // Once a write has started the operator must not blindly retry, even
    // when our peer committed and the response was lost or malformed.
    let reply = (|| -> Result<Reply> {
        peer.write_all(&bytes)?;
        bytes.clear();
        let reply_limit = OPERATOR_REPLY_LIMIT + (crate::inspection::INPUT_SAMPLE_FRAME - crate::inspection::owner::ROOT_SAMPLE_FRAME);
        BufReader::new(peer).take((reply_limit + 1) as u64).read_until(b'\n', &mut bytes)?;
        ensure!(bytes.len() <= reply_limit && bytes.last() == Some(&b'\n'), "Incomplete agent context response");
        let reply: Reply = serde_json::from_slice(&bytes).map_err(|_| anyhow!("Invalid agent context response"))?;
        ensure!(reply.v == version, "Incompatible agent context broker");
        Ok(reply)
    })().map_err(|error| if mutation { OwnerFailure::Unknown.into() } else { error })?;
    match (reply.document, reply.error) {
        (Some(doc), None) => {
            if let Some(expected) = request.expected_revision && !request.action.is_preset()
                && expected.checked_add(1) != Some(doc.revision) { return Err(OwnerFailure::Unknown.into()); }
            if input_edit && (request.expected_scope.is_none() || request.expected_scope != doc.live_scope ||
                doc.live.as_ref().is_none_or(|l| l.request_inputs.is_none())) { return Err(OwnerFailure::Unknown.into()); }
            validate_owner_document(&doc, &request.action)
                .map_err(|error| if mutation { OwnerFailure::Unknown.into() } else { error })?;
            Ok(doc)
        }
        (None, Some(error)) => Err(error.into()),
        _ if mutation => Err(OwnerFailure::Unknown.into()),
        _ => anyhow::bail!("Invalid agent context response"),
    }
}

pub fn configured_owner_request(api_url: &str, request: &OwnerRequest) -> Result<OwnerDocument> {
    if let Some(socket) = std::env::var_os(TRUSTED_LOCAL_SOCKET) {
        return send_owner_request(api_url, request, || trusted_local_peer(Path::new(&socket)));
    }
    let socket = std::env::var_os("TRACKR_CONTEXT_OPERATOR_SOCKET").context("Agent context operator socket is not configured")?;
    let uid = std::env::var("TRACKR_CONTEXT_BACKEND_UID").ok().and_then(|v| v.parse().ok())
        .context("Agent context requires the expected backend UID")?;
    owner_request(Path::new(&socket), uid, api_url, request)
}

/// Authorize exactly one selection over the configured Linux operator channel.
/// Never prints a secret and never overwrites (or follows) a destination file.
#[allow(clippy::too_many_arguments)]
pub fn mint(socket: &Path, expected_backend_uid: u32, api_url: &str, project_id: Uuid, task_id: Uuid,
    owner: &ContextOwner, entries: bool, draft: bool, destination: &Path) -> Result<()> {
    ensure!(!draft || entries, "Draft authorization also requires --disclosed-entries");
    let configured_origin = origin(api_url)?;
    let (dest_dir, dest_name) = private_file_target(destination)?;
    let mut peer = operator_peer(socket, expected_backend_uid)?;
    serde_json::to_writer(&mut peer, &MintRequest { project_id, task_id, owner, entries, draft })?;
    peer.write_all(b"\n")?;
    let mut line = Vec::new();
    BufReader::new(peer).take(FILE_LIMIT + 1).read_until(b'\n', &mut line)?;
    ensure!(line.len() as u64 <= FILE_LIMIT && line.last() == Some(&b'\n'), "Invalid operator response");
    #[derive(Deserialize)]
    #[serde(tag = "status", rename_all = "lowercase")]
    enum MintReply { Ok(PrivateGrant), Denied }
    let MintReply::Ok(granted) = serde_json::from_slice(&line).map_err(|_| anyhow!("Operator grant refused"))?
        else { anyhow::bail!("Operator grant refused") };
    granted.validate()?;
    granted.endpoint(&configured_origin, project_id, task_id, owner, "context")?;
    let mut file = OpenOptions::new().write(true).mode(0o600).create_new(true).custom_flags(libc::O_NOFOLLOW)
        .open(at(&dest_dir, dest_name)).context("Cannot create new private reader grant file")?;
    #[derive(Serialize)]
    struct GrantFile<'a> {
        project_id: Uuid,
        task_id: Uuid,
        api_url: &'a str,
        #[serde(flatten)]
        body: ReadBody<'a>,
    }
    serde_json::to_writer(&mut file, &GrantFile {
        project_id, task_id, api_url: &configured_origin, body: granted.body(),
    })?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn preset_directory_receipts_are_strictly_typed_and_list_only() {
        let mut doc = OwnerDocument { presets:Some(vec!["Alpha.zip".into()]), ..OwnerDocument::default() };
        assert!(validate_owner_document(&doc,&Operation::ListPresets).is_err());
        for invalid in ["CategoryPresets","/a/../b/CategoryPresets","/valid/ContextPresets"] {
            doc.preset_directory = Some(invalid.into());
            assert!(validate_owner_document(&doc,&Operation::ListCategoryPresets).is_err());
        }
        doc.preset_directory = Some("/valid/CategoryPresets".into());
        assert!(validate_owner_document(&doc,&Operation::ListCategoryPresets).is_ok());
        assert!(validate_owner_document(&doc,&Operation::ListPresets).is_err());
        doc.presets = None;
        doc.preset = Some("Alpha.zip".into());
        let save = Operation::SaveCategoryPreset { name:"Alpha".into(), category_id:Uuid::new_v4(), session_id:"session".into(), stamp:"seen".into() };
        assert!(validate_owner_document(&doc,&save).is_err());
        doc.preset_directory = None;
        assert!(validate_owner_document(&doc,&save).is_ok());
        assert!(validate_owner_document(&doc,&Operation::Read).is_err());
    }

    #[test]
    fn local_peer_requires_private_canonical_socket_and_strict_peer_remains_distinct() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let socket = root.join("owner.sock");
        let chmod = |path: &Path, mode| std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        chmod(&root, 0o700);
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        chmod(&socket, 0o600);
        let uid = unsafe { libc::geteuid() };
        assert!(operator_peer(&socket, uid).is_err());
        if uid == 0 {
            assert!(trusted_local_peer(&socket).is_err());
            return;
        }
        assert!(trusted_local_peer(&socket).is_ok());
        assert!(connect_peer(&socket, uid.wrapping_add(1)).is_err());
        assert!(trusted_local_peer(Path::new("owner.sock")).is_err());
        assert!(trusted_local_peer(&root.join("./owner.sock")).is_err());
        let alias = root.join("alias");
        symlink(&socket, &alias).unwrap();
        assert!(trusted_local_peer(&alias).is_err());
        let dir_link = root.join("dir-link");
        symlink(&root, &dir_link).unwrap();
        assert!(trusted_local_peer(&dir_link.join("owner.sock")).is_err());
        chmod(&socket, 0o660);
        assert!(trusted_local_peer(&socket).is_err());
        chmod(&socket, 0o600);
        chmod(&root, 0o750);
        assert!(trusted_local_peer(&socket).is_err());
    }

    #[test]
    fn private_revision_confirmation_requires_the_exact_selection_and_epoch() {
        use crate::inspection::owner::{LiveContext, LiveScope, LoadedSnapshot};
        let epoch = Uuid::new_v4();
        let cursor = Operation::ReadSince {session_id:"root".into(),stamp:"old".into(),epoch};
        let mut doc = OwnerDocument {live_scope:Some(LiveScope {session_id:"root".into(),epoch}),
            connected:Some(true),live_unchanged:true,..Default::default()};
        assert!(validate_owner_document(&doc,&cursor).is_ok());
        assert!(validate_owner_document(&doc,&Operation::Read).is_err());
        doc.live_scope.as_mut().unwrap().epoch = Uuid::new_v4();
        assert!(validate_owner_document(&doc,&cursor).unwrap_err().is::<OwnerFailure>());
        doc.live_scope.as_mut().unwrap().epoch = epoch;
        doc.live_scope.as_mut().unwrap().session_id = "other".into();
        assert!(validate_owner_document(&doc,&cursor).is_err());
        doc.live_scope.as_mut().unwrap().session_id = "root".into();
        doc.live = Some(LiveContext::from_projection("root".into(),"new".into(),LoadedSnapshot::default(),vec![],vec![],vec![]));
        assert!(validate_owner_document(&doc,&cursor).is_err());
        doc.live_unchanged = false;
        assert!(validate_owner_document(&doc,&cursor).is_ok());
        doc.live_scope = None;
        assert!(validate_owner_document(&doc,&Operation::Read).is_err());
    }

    #[test]
    fn observed_bytes_require_a_complete_local_receipt_and_cannot_confirm_a_write_or_cursor() {
        use crate::inspection::owner::{LiveContext, LiveScope, LoadedSnapshot};
        use serde_json::json;
        let epoch = Uuid::new_v4();
        let cursor = Operation::ReadSince {session_id:"root".into(),stamp:"old live stamp".into(),epoch};
        let observation = json!({"session_id":"root","request_inputs":{"revision":"r1","rows":[
            {"id":"one","category":"input","label":"text","kind":"text","effect":"original","text":"seen"}
        ],"receipt":{"id":"serial","sha256":"ab".repeat(32),"bindings":[{"path":"/input/0/text","row":"one","start":0,"end":4}]}}});
        let mut doc = OwnerDocument { live_scope:Some(LiveScope {session_id:"root".into(),epoch}), connected:Some(true),
            request_observation:Some(serde_json::from_value(observation.clone()).unwrap()), ..Default::default() };
        assert!(validate_owner_document(&doc,&Operation::Read).is_ok());
        assert!(validate_owner_document(&doc,&cursor).is_ok());
        assert!(validate_owner_document(&doc,&Operation::Add {text:"not a grant".into()}).is_err());
        doc.live_unchanged = true;
        assert!(validate_owner_document(&doc,&cursor).is_err());
        doc.live_unchanged = false;
        doc.live = Some(LiveContext::from_projection("root".into(),"stamp".into(),LoadedSnapshot::default(),vec![],vec![],vec![]));
        assert!(validate_owner_document(&doc,&Operation::Read).is_err());
        doc.live = None;
        for path in ["/request_inputs/receipt", "/request_inputs/receipt/sha256", "/request_inputs/receipt/bindings/0"] {
            let mut incomplete = observation.clone();
            let (parent, field) = path.rsplit_once('/').unwrap();
            let parent = incomplete.pointer_mut(parent).unwrap();
            if let Some(fields) = parent.as_object_mut() { fields.remove(field); }
            else { parent.as_array_mut().unwrap().clear(); }
            doc.request_observation = Some(serde_json::from_value(incomplete).unwrap());
            assert!(validate_owner_document(&doc,&cursor).is_err());
        }
        let mut wrong_span = observation.clone();
        wrong_span["request_inputs"]["receipt"]["bindings"][0]["end"] = 400.into();
        doc.request_observation = Some(serde_json::from_value(wrong_span).unwrap());
        assert!(validate_owner_document(&doc,&cursor).is_err());
        let mut unbound = observation.clone();
        let mut other = unbound["request_inputs"]["rows"][0].clone();
        other["id"] = "two".into();
        unbound["request_inputs"]["rows"].as_array_mut().unwrap().push(other);
        doc.request_observation = Some(serde_json::from_value(unbound).unwrap());
        assert!(validate_owner_document(&doc,&cursor).is_err());
        doc.request_observation = Some(serde_json::from_value(observation).unwrap());
        doc.live_scope.as_mut().unwrap().session_id = "replacement".into();
        assert!(validate_owner_document(&doc,&Operation::Read).is_err());
        doc.live_scope = None;
        assert!(validate_owner_document(&doc,&Operation::Read).is_err());
    }

    #[test]
    fn grant_file_requires_private_inode_and_exact_selection() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let permissions = |mode| std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(root, permissions(0o700)).unwrap();
        let path = root.join("reader");
        let project = Uuid::new_v4();
        let task = Uuid::new_v4();
        let owner = ContextOwner::Managed { agent_id: Uuid::new_v4() };
        std::fs::write(&path, serde_json::to_vec(&serde_json::json!({
            "project_id":project,"task_id":task,"owner":owner,"api_url":"http://127.0.0.1:8123",
            "grant":"ab".repeat(32)
        })).unwrap()).unwrap();
        std::fs::set_permissions(&path, permissions(0o600)).unwrap();
        let grant = PrivateGrant::load(&path).unwrap();
        let expected = "http://127.0.0.1:8123";
        assert_eq!(grant.endpoint(expected, project, task, &owner, "context").unwrap(),
            format!("{expected}/api/tasks/{task}/context?project_id={project}"));
        for url in ["http://127.0.0.1:8124", "http://localhost:8123", "http://127.0.0.1:8123/?other", "https://example.org"] {
            assert!(grant.endpoint(url, project, task, &owner, "context").is_err());
        }
        assert!(grant.endpoint(expected, project, Uuid::new_v4(), &owner, "context").is_err());
        let link = root.join("link");
        symlink(&path, &link).unwrap();
        assert!(PrivateGrant::load(&link).is_err());
        symlink(root, root.join("dir-link")).unwrap();
        assert!(PrivateGrant::load(&root.join("dir-link/reader")).is_err());
        std::fs::set_permissions(&path, permissions(0o640)).unwrap();
        assert!(PrivateGrant::load(&path).is_err());
        std::fs::set_permissions(&path, permissions(0o600)).unwrap();
        std::fs::hard_link(&path, root.join("alias")).unwrap();
        assert!(PrivateGrant::load(&path).is_err());
    }
}
