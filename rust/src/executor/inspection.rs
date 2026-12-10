//! A second, read-only path to the *captured* managed root. Never lock a slot
//! held by a running turn, start an agent, enumerate journals or resume a seat.
use super::*;
use crate::inspection::{ContextCategory,ContextEntry,ContextOwner,ContextWindow,Selection,database_id,nonce};
use sha2::{Digest,Sha256};
use std::{os::unix::fs::{FileTypeExt,PermissionsExt}, sync::LazyLock};
use tokio::{io::AsyncWriteExt, net::{UnixListener,UnixStream}};

mod owner;
mod reconnect;
pub(super) use reconnect::LaunchKey;
pub(super) use owner::{needs_owner_restore, reconnect_slot, restore_owner_context};
pub(crate) use owner::{OwnerProof, annotate_native_context, attest_grant, edit_request_input, export_preset, follow, import_preset, operator_view, save_live, verify_owner};
pub(super) use owner::approve as approve_owner_text;

const V:&str="trackr.context/1";
const LIMIT:usize=64*1024;
type Sample<T,E=&'static str> = std::result::Result<T,E>;
const UNAVAILABLE:&str="The selected owner does not attest a readable context.";
const STALE:&str="The owner or context changed before confirmation.";
const INVALID:&str="The owner did not supply a valid bounded context projection.";
// Only a nonce/scope-matched reply on the authenticated root channel yields BUSY.
pub(crate) const BUSY: &str = "The owner is busy; refresh after it settles.";

pub(super) fn wrapper(directory:&Path,api_url:&str,recovery:bool,key:Option<&LaunchKey>,alma:Option<&super::mcp_approval::Profile>)->Result<String> {
    let backend=ProcessIdentity::read(std::process::id()).ok_or("Missing backend identity.")?;
    let mut options=json!({"directory":path(directory)?,"apiUrl":api_url,"recovery":recovery,"dashboardUnit":std::env::var("TRACKR_DASHBOARD_UNIT").ok(),"backendPid":backend.pid,"backendStartTicks":backend.start_ticks().ok_or("Missing backend start time.")?.to_string()});
    if let Some(key) = key { options["contextVerifyKey"] = Value::String(key.verify_key()); }
    if let Some(profile) = alma { options["alma"] = json!(profile); }
    Ok(format!("import {{ agentPauseGate }} from \"@oh-my-pi/pi-agent-core\";\nimport bridge from \"./protocol.ts\";\nexport default (pi, host) => bridge(pi, {}, agentPauseGate, host);\n",
        options))
}
pub(super) fn bridge_pin(wrapper:&str)->String {
    let mut h=Sha256::new();
    for bytes in [wrapper.as_bytes(),include_bytes!("../../assets/omp_bridge.ts"),include_bytes!("../../assets/omp_context.ts"),include_bytes!("../../assets/omp_questions.ts"),include_bytes!("../../assets/omp_todos.ts"),include_bytes!("../../assets/omp_screenshots.ts")] {h.update(Sha256::digest(bytes));}
    format!("{:x}",h.finalize())
}
struct Disclosure {
    hash: [u8; 32],
    truncated: bool,
    // Only long, already-published bodies need local expansion. Never expand a
    // matching prefix without a second witness for the exact complete body.
    complete: Option<(String, Box<str>)>,
}
impl Disclosure {
    fn new(text: &str) -> Self {
        let mut n = text.len().min(crate::inspection::MAX_TEXT);
        while !text.is_char_boundary(n) { n -= 1; }
        let truncated = n < text.len();
        let complete = (truncated && text.len() <= crate::inspection::MAX_PUBLISHED_TEXT)
            .then(|| (format!("{:x}", Sha256::digest(text.as_bytes())), text.into()));
        Self { hash: Sha256::digest(&text.as_bytes()[..n]).into(), truncated, complete }
    }
    fn matches(&self, raw: &str, truncated: bool) -> bool {
        self.truncated == truncated && raw.len() <= crate::inspection::MAX_TEXT
            && self.hash == <[u8;32]>::from(Sha256::digest(raw.as_bytes()))
    }
    fn complete_body(&self, digest: &str) -> Option<&str> {
        self.complete.as_ref().filter(|(hash, _)| hash == digest).map(|(_, body)| body.as_ref())
    }
}
struct Seat {
    agent: SpaceAgent,
    occupancy: Uuid,
    instance: Uuid,
    dispatch: Uuid,
    request: Option<Disclosure>,
    result: std::sync::OnceLock<Disclosure>,
}
static SEATS:LazyLock<StdMutex<HashMap<Selection,Arc<Seat>>>>=LazyLock::new(|| StdMutex::new(HashMap::new()));
// A roster entry or an imported runtime row alone never grants this binding.
// Only a new, positively opted-in supervised launch in this backend process
// can serve ordinary native submissions on its retained seat.
type NativeSeats = HashMap<Uuid,(crate::inspection::DatabaseId,Arc<Seat>)>;
static SUPERVISED: LazyLock<StdMutex<NativeSeats>> = LazyLock::new(|| StdMutex::new(HashMap::new()));

pub(super) fn supervise(executor:&VerifiedOmpExecutor, agent:&SpaceAgent, ready:&Value, occupancy:Option<Uuid>, key:Option<&LaunchKey>) -> Result<()> {
    if executor.herdr.is_coexistence() && !executor.herdr.is_private_editor() { return Ok(()); }
    owner::supervise(executor,agent,ready,occupancy,owner::Attach::Launch(key))?;
    if agent.runtime.as_ref().is_some_and(|r| r.slot != recovery_owner::SLOT) {
        supervise_reader(&executor.database,agent,ready,occupancy);
    }
    Ok(())
}
fn supervise_reader(database:&Path, agent:&SpaceAgent, ready:&Value, occupancy:Option<Uuid>) {
    if ready["contextCapability"] != V { return; }
    let Some(instance) = ready["questionInstanceId"].as_str().and_then(|s| Uuid::parse_str(s).ok()).filter(|id| !id.is_nil()) else {return};
    let (Some(identity),Some(occupancy),Ok(db)) = (agent.runtime.as_ref(),occupancy,database_id(database)) else {return};
    let seat = Seat {agent:agent.clone(),occupancy,instance,dispatch:identity.id,request:None,result:std::sync::OnceLock::new()};
    if let Ok(mut seats) = SUPERVISED.lock() { seats.insert(identity.id,(db,Arc::new(seat))); }
}
pub(super) fn release_supervision(database: &Path, runtime: Uuid) {
    let Ok(db) = database_id(database) else { return };
    owner::release(db,runtime);
    reconnect::retire_unheld(database,runtime);
    if let Ok(mut seats) = SUPERVISED.lock() && seats.get(&runtime).is_some_and(|(id,_)| *id == db) { seats.remove(&runtime); }
}
pub(crate) fn native_instance(s:&Selection, runtime:Uuid, proof:&crate::inspection::NativeProof) -> Option<Uuid> {
    let ContextOwner::Native{agent_id,occupancy_id,..} = &s.owner else {return None};
    let seats = SUPERVISED.lock().ok()?;
    let (db,seat) = seats.get(&runtime)?;
    let a = &seat.agent;
    let id = a.runtime.as_ref()?;
    (*db == s.db && id.project == s.project && id.endpoint == proof.endpoint
        && id.workspace_durable_id == Some(proof.durable) && a.session.as_ref() == Some(&proof.session)
        && a.session_file.as_ref()?.to_str() == Some(proof.file.as_str()) && a.tab.as_ref() == Some(&proof.tab)
        && a.pane.as_ref() == Some(agent_id) && seat.occupancy == *occupancy_id).then_some(seat.instance)
}
fn selected_seat(s:&Selection, dispatch:Uuid) -> Option<Arc<Seat>> {
    match &s.owner {
        ContextOwner::Managed{..} => SEATS.lock().ok()?.get(s).filter(|v|v.dispatch==dispatch).cloned(),
        ContextOwner::Native{occupancy_id,agent_id,..} => {
            let map = SUPERVISED.lock().ok()?;
            let (db,seat)=map.get(&dispatch)?;
            (*db==s.db && seat.occupancy==*occupancy_id && seat.agent.pane.as_ref()==Some(agent_id)
                && !SEATS.lock().ok()?.values().any(|v| v.agent.runtime.as_ref().is_some_and(|i|i.id==dispatch)))
                .then(|| seat.clone())
        }
    }
}
pub(super) struct Enrollment { key: Selection, dispatch: Uuid }
impl Enrollment {
    pub(super) async fn complete(&self, executor: &VerifiedOmpExecutor, output: &str, receipt: &Value) {
        let seat = SEATS.lock().ok().and_then(|map| map.get(&self.key).cloned());
        if let Some(seat) = seat.filter(|seat| seat.dispatch == self.dispatch)
            && let Some(blocks) = receipt.pointer("/message/content").and_then(Value::as_array)
        {
            let mut visible = blocks.iter().filter(|b| b["type"] == "text");
            if !output.is_empty() && visible.next().and_then(|b| b["text"].as_str()) == Some(output)
                && visible.next().is_none()
            {
                let _ = seat.result.set(Disclosure::new(output));
                owner::approve(&seat.agent,output,None);
            }
        }
        crate::inspection::capture_completion(&executor.database, executor, &self.key, self.dispatch).await;
    }
}
impl Drop for Enrollment {
    fn drop(&mut self) { if let Ok(mut seats)=SEATS.lock() && seats.get(&self.key).is_some_and(|s|s.dispatch==self.dispatch) {seats.remove(&self.key);} }
}
/// Called only after the private bridge accepted this exact managed command.
/// Enrollment is optional, never changes dispatch or creates native authority.
pub(super) fn enroll(database:&Path,agent:&SpaceAgent,task:&Task,occupancy:Option<Uuid>,run:&str)->Option<Enrollment> {
    let ready=read_receipt(&agent.directory.join("ready.json")).ok()??;
    if ready["contextCapability"]!=V || ready["sessionId"].as_str()!=agent.session.as_deref() || ready["pid"].as_u64()!=Some(u64::from(agent.root.as_ref()?.pid)) {return None;}
    let instance=Uuid::parse_str(ready["questionInstanceId"].as_str()?).ok().filter(|u|!u.is_nil())?;
    let key=Selection{db:database_id(database).ok()?,project:task.project_id,task:task.id,owner:ContextOwner::Managed{agent_id:task.agent_id?},attempt:Some(task.execution_attempt?)};
    let dispatch=Uuid::parse_str(run).ok()?;
    let public=task.description.as_deref().unwrap_or(&task.title);
    let seat = Seat { agent: agent.clone(), occupancy: occupancy?, instance, dispatch,
        request: Some(Disclosure::new(public)), result: std::sync::OnceLock::new() };
    SEATS.lock().ok()?.insert(key.clone(), Arc::new(seat));
    Some(Enrollment{key,dispatch})
}
pub(crate) fn dispatch(s:&Selection,session:&str,instance:Uuid,runtime:Uuid)->Option<Uuid> {
    let map=SEATS.lock().ok()?;let seat=map.get(s)?;
    (seat.agent.session.as_deref()==Some(session) && seat.instance==instance && seat.agent.runtime.as_ref()?.id==runtime).then_some(seat.dispatch)
}
/// A failed native read can be retried; a received witness contradicting a
/// captured root must not be retried as though it were transport loss.
pub(super) enum RestoreFailure { Transport, Refused(&'static str) }
impl From<&'static str> for RestoreFailure {
    fn from(reason: &'static str) -> Self { Self::Refused(reason) }
}
impl RestoreFailure {
    fn native(error: HerdrError) -> Self {
        match error {
            HerdrError::Timeout | HerdrError::Unavailable | HerdrError::StandaloneServerAbsent(_)
                | HerdrError::GuardTransport { .. } => Self::Transport,
            _ => Self::Refused(STALE),
        }
    }
}
async fn attest_root(executor:&VerifiedOmpExecutor,agent:&SpaceAgent,project:Uuid,occupancy:Uuid)->Sample<()> {
    verify_root(executor, agent, project, occupancy).await.map_err(|error| match error {
        RestoreFailure::Transport => UNAVAILABLE, RestoreFailure::Refused(reason) => reason,
    })
}
async fn verify_root(executor:&VerifiedOmpExecutor,agent:&SpaceAgent,project:Uuid,occupancy:Uuid)->Result<(), RestoreFailure> {
        let identity=agent.runtime.as_ref().ok_or(UNAVAILABLE)?;
        let root=agent.root.as_ref().ok_or(UNAVAILABLE)?;
        let pane=agent.pane.as_deref().ok_or(UNAVAILABLE)?;
        let durable=identity.workspace_durable_id.ok_or(UNAVAILABLE)?;
        // A compiled, explicitly selected OMP executable is required. A shell,
        // interpreter, same basename or new installation is not this root.
        let source = executor.captured_source(project, &identity.endpoint, &identity.incarnation).map_err(|_|UNAVAILABLE)?;
        if source.is_coexistence() && !source.is_private_editor() { return Err(UNAVAILABLE.into()); }
        let selected=std::env::var_os(if source.is_private_editor() {"TRACKR_PRIVATE_OMP_BIN"} else {"TRACKR_OMP_BIN"})
            .map(PathBuf::from).filter(|p|p.is_absolute()).ok_or(UNAVAILABLE)?;
        let expected=fs::metadata(selected).map_err(|_|UNAVAILABLE)?;
        let executable=fs::metadata(format!("/proc/{}/exe",root.pid)).map_err(|_|UNAVAILABLE)?;
        if expected.dev()!=executable.dev() || expected.ino()!=executable.ino() || identity.project!=project || identity.boot!=boot_identity().map_err(|_|UNAVAILABLE)? || !root.alive() {return Err(STALE.into());}
        let processes=source.command(&["pane","process-info","--pane",pane]).await.map_err(RestoreFailure::native)?;
        VerifiedOmpExecutor::check_bridge_witness(agent,&processes).map_err(|_| STALE)?;
        let witness=source.context_agent_witness(pane,&agent.workspace,agent.tab.as_deref().ok_or(STALE)?,durable).await.map_err(RestoreFailure::native)?;
        witness.require_selected_occupancy(Some(occupancy)).map_err(|_|STALE)?;
        if witness.session_file().is_none() || witness.session_file()!=agent.session_file.as_ref().and_then(|p|p.to_str()) || !root.alive() {return Err(STALE.into());}
        Ok(())
}
impl Seat {
    async fn attest(&self,executor:&VerifiedOmpExecutor,s:&Selection)->Sample<()> {
        let agent=&self.agent;
        if selected_seat(s,self.dispatch).is_none() {return Err(STALE);}
        attest_root(executor,agent,s.project,self.occupancy).await?;
        let ready=read_receipt(&agent.directory.join("ready.json")).map_err(|_|STALE)?.ok_or(STALE)?;
        if ready["contextCapability"]!=V || ready["questionInstanceId"].as_str().and_then(|s|Uuid::parse_str(s).ok())!=Some(self.instance) || selected_seat(s,self.dispatch).is_none() {return Err(STALE);}
        Ok(())
    }
}

/// Unlink only our socket inode; never clean up a replacement or follow a link.
pub(crate) struct SocketFile { path:PathBuf, inode:(u64,u64) }
impl SocketFile {
    pub(crate) fn inode(&self) -> (u64, u64) { self.inode }
    pub(crate) fn protect(path: &Path, mode: u32) -> std::io::Result<Self> {
        use std::os::fd::AsRawFd;
        // chmod(path) follows a last-component symlink. Pin the node first;
        // the procfs magic link names this open inode, not the mutable path.
        let node = OpenOptions::new().read(true)
            .custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(path)?;
        let m = node.metadata()?;
        if !m.file_type().is_socket() || m.uid() != unsafe {libc::geteuid()} || m.nlink()!=1 {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        let file = Self {path:path.to_owned(), inode:(m.dev(),m.ino())};
        fs::set_permissions(format!("/proc/self/fd/{}",node.as_raw_fd()),fs::Permissions::from_mode(mode))?;
        Ok(file)
    }
}
impl Drop for SocketFile {
    fn drop(&mut self){if fs::symlink_metadata(&self.path).ok().map(|m|(m.dev(),m.ino()))==Some(self.inode) {let _=fs::remove_file(&self.path);}}
}
/// No pipelining. Refuse an overlong, unterminated or multi-frame reply without
/// ever allocating more than the frame bound, even for a malicious peer.
pub(crate) async fn frame(stream:&mut UnixStream,max:usize)->Sample<Vec<u8>> {
    let mut out=Vec::new();let mut chunk=[0u8;4096];
    loop {let count=stream.read(&mut chunk).await.map_err(|_|INVALID)?;
        if count==0 || out.len()+count>=max {return Err(INVALID);}
        if let Some(i)=chunk[..count].iter().position(|b|*b==b'\n') {
            if i+1!=count {return Err(INVALID);}out.extend_from_slice(&chunk[..i]);return Ok(out);
        }
        out.extend_from_slice(&chunk[..count]);
    }
}

fn authenticate_peer(stream: &UnixStream, uid: u32, root: &ProcessIdentity) -> Sample<()> {
    let cred = stream.peer_cred().map_err(|_| UNAVAILABLE)?;
    if cred.uid() == uid && cred.pid().and_then(|p|u32::try_from(p).ok()) == Some(root.pid) && root.alive() {
        Ok(())
    } else { Err(UNAVAILABLE) }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BodyWitnesses { user: Option<String>, assistant: Option<String> }
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Page {
    pub sampled_at_ms:u64,pub window:Option<ContextWindow>,pub categories:Vec<ContextCategory>,pub entries:Vec<ContextEntry>,
    complete: Option<BodyWitnesses>,
}
impl Page {
    fn valid(&self,seat:&Seat,entries:bool)->bool {
        let allowed=|s:&str|matches!(s,"user"|"assistant"|"tool_calls"|"tool_results");
        let mut seen=HashSet::new();
        self.categories.len()<=9 && self.entries.len()<=32 && (entries || (self.entries.is_empty() && self.categories.is_empty()))
            && self.categories.iter().all(|c|seen.insert(c.id.as_str()) && (allowed(&c.id) ||
                (c.estimate.is_some_and(|n| n>0) && matches!(c.id.as_str(),"system"|"instructions"|"skills"|"tool_definitions"|"system_context"))))
            && self.entries.iter().all(|e|allowed(&e.category) && e.tool.is_none() && matches!((e.category.as_str(),e.label.as_str()),("user","Task request"|"User prompt")|("assistant","Assistant response")|("tool_calls","Tool call")|("tool_results","Tool result"))
                && (e.raw.is_some() || (e.estimate.is_none() && !e.truncated))
                && e.raw.as_deref().is_none_or(|v| match e.category.as_str() {
                    "user" => seat.request.as_ref().is_some_and(|a| a.matches(v,e.truncated)),
                    "assistant" => seat.result.get().is_some_and(|a| a.matches(v, e.truncated)),
                    _ => false,
                }))
    }
    fn expand_confirmed(&mut self, seat: &Seat) -> Sample<()> {
        let Some(witnesses) = self.complete.take() else { return Ok(()) };
        for (category, witness, disclosure) in [("user", witnesses.user, seat.request.as_ref()),
            ("assistant", witnesses.assistant, seat.result.get())] {
            let Some(witness) = witness else { continue };
            let body = disclosure.and_then(|d| d.complete_body(&witness)).ok_or(INVALID)?;
            let mut rows = self.entries.iter_mut().filter(|e| e.category == category && e.truncated);
            let row = rows.next().ok_or(INVALID)?;
            if rows.next().is_some() { return Err(INVALID); }
            row.raw = Some(body.to_owned());
            row.truncated = false;
        }
        Ok(())
    }
}
struct Channel {stream:UnixStream,scope:Value,deadline:u64,entries:bool}
impl Channel {
    async fn exchange(&mut self,op:&str,reference:Option<(&str,&Value)>)->Sample<Value>{
        let nonce=nonce().map_err(|_|UNAVAILABLE)?;
        let mut req=json!({"v":V,"op":op,"nonce":nonce,"scope":self.scope,"deadline_ms":self.deadline,"entries":self.entries});
        if let Some((snapshot,stamp))=reference {req["snapshot"]=json!(snapshot);req["stamp"]=stamp.clone();}
        let mut bytes=serde_json::to_vec(&req).map_err(|_|INVALID)?;bytes.push(b'\n');if bytes.len()>=LIMIT{return Err(INVALID);}
        self.stream.write_all(&bytes).await.map_err(|_|STALE)?;
        let val:Value=serde_json::from_slice(&frame(&mut self.stream,LIMIT).await?).map_err(|_|INVALID)?;
        let obj=val.as_object().ok_or(INVALID)?;
        if val["v"]!=V || val["op"]!=op || val["nonce"]!=nonce || val["scope"]!=self.scope {return Err(STALE);}
        if val["status"]!="ok" {
            if obj.len()!=5 {return Err(INVALID);}
            return Err(match val["status"].as_str(){Some("unsupported")=>"The owner does not support context inspection.",Some("busy")=>BUSY,Some("stale"|"expired"|"wrong_owner")=>STALE,Some("unavailable"|"denied")=>UNAVAILABLE,_=>INVALID});
        }
        if obj.len()!=if op=="page"{8}else{7} || !obj.contains_key("snapshot") || !obj.contains_key("stamp") || (op=="page" && !obj.contains_key("data")) {return Err(INVALID);}
        if let Some((snapshot,stamp))=reference && (val["snapshot"]!=snapshot || &val["stamp"]!=stamp) {return Err(STALE);}
        Ok(val)
    }
}
pub(crate) async fn sample(executor:&VerifiedOmpExecutor,s:&Selection,dispatch:Uuid,entries:bool,limit:Duration,
    authorized: impl Fn() -> bool) -> Sample<(Page,String,u64)> {
    if database_id(&executor.database).ok()!=Some(s.db) {return Err(UNAVAILABLE);}
    let seat = selected_seat(s,dispatch).ok_or(STALE)?;
    seat.attest(executor,s).await?;
    let agent=&seat.agent;let root=agent.root.as_ref().ok_or(STALE)?;
    let dir=fs::symlink_metadata(&agent.directory).map_err(|_|UNAVAILABLE)?;
    let uid=unsafe{libc::geteuid()};
    if !dir.is_dir() || dir.uid()!=uid || dir.mode()&0o077!=0 {return Err(UNAVAILABLE);}
    let socket=agent.directory.join("context.sock");
    let listener=UnixListener::bind(&socket).map_err(|_|"The owner is already being sampled or the channel is unavailable.")?;
    let _unlink=SocketFile::protect(&socket,0o600).map_err(|_|UNAVAILABLE)?;
    let (stream,_)=listener.accept().await.map_err(|_|UNAVAILABLE)?;
    authenticate_peer(&stream, uid, root)?;
    let now=pause_timestamp().map_err(|_|UNAVAILABLE)?;
    let run_id=matches!(s.owner,ContextOwner::Managed{..}).then(||dispatch.simple().to_string());
    let scope=json!({"project_id":s.project,"task_id":s.task,"owner":s.owner,"attempt":s.attempt,"run_id":run_id,"session_id":agent.session,"instance_id":seat.instance,"pid":root.pid,"start_ticks":root.start_ticks().ok_or(STALE)?.to_string()});
    let mut channel=Channel{stream,scope,entries,deadline:now.saturating_add(limit.as_millis() as u64)};
    if !authorized() {return Err(STALE);}
    let opened=channel.exchange("open",None).await?;
    let handle=opened["snapshot"].as_str().filter(|s|!s.is_empty() && s.len()<=128).ok_or(INVALID)?;
    let stamp = &opened["stamp"];
    let generation = stamp["generation"].as_u64().ok_or(INVALID)?;
    if stamp.as_object().is_none_or(|o| o.len() != 1) { return Err(INVALID); }
    let reference=Some((handle,stamp));
    if !authorized() {return Err(STALE);}
    let mut page=channel.exchange("page",reference).await?;
    let mut data:Page=serde_json::from_value(page["data"].take()).map_err(|_|INVALID)?;
    if data.sampled_at_ms<now || data.sampled_at_ms>channel.deadline || !data.valid(&seat,entries) {return Err(INVALID);}
    if !authorized() {return Err(STALE);}
    channel.exchange("confirm",reference).await?;
    seat.attest(executor,s).await?;
    data.expand_confirmed(&seat)?;
    // Parallel results can confirm their calls in completion order. Preserve
    // source order for ties, and never assign a time to an undated entry.
    if data.entries.iter().all(|entry| entry.timestamp_ms.is_some()) {
        data.entries.sort_by_key(|entry| entry.timestamp_ms);
    }
    Ok((data,handle.to_owned(),generation))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn peer_authentication_requires_the_exact_process_not_just_uid() {
        let (stream,_peer) = UnixStream::pair().unwrap();
        let uid=unsafe {libc::geteuid()};
        let root=ProcessIdentity::read(std::process::id()).unwrap();
        assert!(authenticate_peer(&stream,uid,&root).is_ok());
        // The same genuine peer under the same UID is not a different captured root.
        let other=ProcessIdentity::read(unsafe {libc::getppid()} as u32).unwrap();
        assert!(authenticate_peer(&stream,uid,&other).is_err());
        assert!(authenticate_peer(&stream,uid.wrapping_add(1),&root).is_err());
    }

    #[tokio::test]
    async fn busy_requires_an_exact_scope_and_fresh_nonce() {
        for (wrong_scope, wrong_nonce, status, expected) in [
            (false, false, "busy", BUSY),
            (true, false, "busy", STALE),
            (false, true, "busy", STALE),
            (false, false, "denied", UNAVAILABLE),
        ] {
            let (client, mut server) = UnixStream::pair().unwrap();
            let owner = tokio::spawn(async move {
                let r: Value = serde_json::from_slice(&frame(&mut server, LIMIT).await.unwrap()).unwrap();
                let mut reply = json!({"v":V,"op":"open","status":status,"scope":r["scope"],"nonce":r["nonce"]});
                if wrong_scope { reply["scope"] = Value::Null; }
                if wrong_nonce { reply["nonce"] = json!("stale"); }
                let mut bytes = serde_json::to_vec(&reply).unwrap();
                bytes.push(b'\n');
                server.write_all(&bytes).await.unwrap();
            });
            let mut c = Channel { stream: client, scope: json!({"selected":"fixture"}), deadline: 5000, entries: false };
            assert_eq!(c.exchange("open", None).await.unwrap_err(), expected);
            owner.await.unwrap();
        }
    }

    #[tokio::test]
    async fn broker_rejects_replayed_or_new_generation_confirmation() {
        for replay in [false,true] {
            let (client,mut server)=UnixStream::pair().unwrap();
            let owner=tokio::spawn(async move {
                let mut nonces=HashSet::new();
                let mut first=Value::Null;
                for op in ["open","page","confirm"] {
                    let r:Value=serde_json::from_slice(&frame(&mut server,LIMIT).await.unwrap()).unwrap();
                    assert!(nonces.insert(r["nonce"].clone().as_str().unwrap().to_owned()));
                    let mut reply=json!({"v":V,"op":op,"status":"ok","scope":r["scope"],"nonce":r["nonce"],"snapshot":"immutable","stamp":{"generation":1}});
                    match op {
                        "open"=>first=r["nonce"].clone(),
                        "page"=>reply["data"]=json!({"sampled_at_ms":0,"window":null,"categories":[],"entries":[]}),
                        "confirm" if replay=>reply["nonce"]=first.clone(),
                        "confirm"=>reply["stamp"]["generation"]=json!(2),
                        _=>unreachable!(),
                    }
                    let mut bytes=serde_json::to_vec(&reply).unwrap();bytes.push(b'\n');
                    server.write_all(&bytes).await.unwrap();
                }
            });
            let mut c=Channel{stream:client,scope:json!({"selected":"fixture"}),deadline:5000,entries:false};
            let opened=c.exchange("open",None).await.unwrap();
            let reference=Some(("immutable",&opened["stamp"]));
            c.exchange("page",reference).await.unwrap();
            assert_eq!(c.exchange("confirm",reference).await.unwrap_err(),STALE);
            owner.await.unwrap();
        }
    }

    #[test]
    fn disclosure_hash_cannot_authorize_modified_or_falsely_complete_text() {
        let prefix="x".repeat(crate::inspection::MAX_TEXT-1);
        let full = format!("{prefix}界");
        let approval = Disclosure::new(&full);
        assert!(approval.matches(&prefix,true));
        assert!(!approval.matches(&prefix,false));
        assert!(!approval.matches("private replacement",true));
        let other = format!("{prefix}異");
        assert!(approval.complete_body(&format!("{:x}", Sha256::digest(other))).is_none());
        assert_eq!(approval.complete_body(&format!("{:x}", Sha256::digest(&full))), Some(full.as_str()));
    }
}

#[cfg(test)]
mod transport_limits {
    use super::*;
    use std::os::unix::fs::symlink;

    #[tokio::test]
    async fn refuses_pipelined_and_oversized_frames() {
        for bytes in [&b"one\ntwo\n"[..],&b"12345678\n"[..]] {
            let (mut reader,mut writer)=UnixStream::pair().unwrap();
            writer.write_all(bytes).await.unwrap();
            assert_eq!(frame(&mut reader,8).await.unwrap_err(),INVALID);
        }
    }

    #[test]
    fn socket_permissions_never_follow_a_replacement_symlink() {
        let dir=tempfile::tempdir().unwrap();
        let file=dir.path().join("keep-private");
        fs::write(&file,b"synthetic").unwrap();
        fs::set_permissions(&file,fs::Permissions::from_mode(0o600)).unwrap();
        let socket=dir.path().join("socket");
        symlink(&file,&socket).unwrap();
        assert!(SocketFile::protect(&socket,0o660).is_err());
        assert_eq!(fs::metadata(&file).unwrap().mode()&0o777,0o600);
    }
}
