//! Installation-only checker bindings. The durable ledger holds authority fingerprints,
//! never a socket address, key selector, program to launch, or artifact location.
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, Metadata, OpenOptions},
    io::Read,
    os::{fd::{AsRawFd, FromRawFd, OwnedFd}, unix::{ffi::OsStrExt, fs::{FileTypeExt, MetadataExt, OpenOptionsExt}}},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, ensure};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::UnixStream};
use uuid::Uuid;

use crate::store::completion_checks::{Enrollment, enroll};

const MANIFEST_ENV: &str = "TRACKR_COMPLETION_CHECKS";
const MANIFEST_BYTES: usize = 1024 * 1024;
const FRAME_BYTES: usize = 64 * 1024;
const TEXT_BYTES: usize = 4096;
const DEADLINE: Duration = Duration::from_secs(10);
const SIGNATURE_DOMAIN: &[u8] = b"trackr.completion-check.reply.v1\0";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    bindings: Vec<Binding>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    project_id: Uuid,
    goals_revision: u64,
    checker_id: String,
    criteria: String,
    socket: PathBuf,
    peer_uid: u32,
    peer_executable: PathBuf,
    public_key_ed25519: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CheckRequest {
    pub check_id: Uuid,
    pub project_id: Uuid,
    pub goals_revision: u64,
    pub criteria: String,
    pub checker_id: String,
    pub candidate_sha256: String,
    pub graph_scope: String,
    pub play_generation: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict { Passed, Failed, Inconclusive }

impl Verdict {
    fn as_bytes(self) -> &'static [u8] {
        match self { Self::Passed => b"passed", Self::Failed => b"failed", Self::Inconclusive => b"inconclusive" }
    }
}

#[derive(Serialize)]
struct Frame<'a> {
    version: u32,
    operation: &'static str,
    request: &'a CheckRequest,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    version: u32,
    request: CheckRequest,
    verdict: Verdict,
    findings: String,
    signature_ed25519: String,
}

fn text(value: &str) -> bool { value.len() <= TEXT_BYTES && !value.trim().is_empty() }

fn decode_hex<const N: usize>(value: &str) -> Result<[u8; N]> {
    fn nibble(byte: u8) -> Option<u8> {
        match byte { b'0'..=b'9' => Some(byte - b'0'), b'a'..=b'f' => Some(byte - b'a' + 10), _ => None }
    }
    ensure!(value.len() == N * 2, "Wrong hex field length");
    let mut result = [0; N];
    for (out, pair) in result.iter_mut().zip(value.as_bytes().chunks_exact(2)) {
        *out = nibble(pair[0]).context("Expected lowercase hex")? << 4 | nibble(pair[1]).context("Expected lowercase hex")?;
    }
    Ok(result)
}

fn signing_key(value: &str) -> Result<[u8; 32]> {
    let key = decode_hex::<32>(value)?;
    // Do not enroll low-order authorities: the signature equation for such a
    // key can be satisfied without a signing secret. RFC 8032 encodes y in
    // little endian with the sign of x in its high bit.
    let mut y = key;
    y[31] &= 0x7f;
    let zero_or_one = y[1..].iter().all(|&b| b == 0) && y[0] <= 1;
    // p-1 is small order; encodings >= p (2^255-19) are noncanonical.
    let near_p = y[31] == 0x7f && y[1..31].iter().all(|&b| b == 0xff) && y[0] >= 0xec;
    // The remaining order-eight points have these two y coordinates (2P has y=0).
    const ORDER_EIGHT: [[u8; 32]; 2] = [
        *b"\x26\xe8\x95\x8f\xc2\xb2\x27\xb0\x45\xc3\xf4\x89\xf2\xef\x98\xf0\xd5\xdf\xac\x05\xd3\xc6\x33\x39\xb1\x38\x02\x88\x6d\x53\xfc\x05",
        *b"\xc7\x17\x6a\x70\x3d\x4d\xd8\x4f\xba\x3c\x0b\x76\x0d\x10\x67\x0f\x2a\x20\x53\xfa\x2c\x39\xcc\xc6\x4e\xc7\xfd\x77\x92\xac\x03\x7a",
    ];
    ensure!(!zero_or_one && !near_p && !ORDER_EIGHT.contains(&y), "Weak or noncanonical checker public key");
    Ok(key)
}

fn fd_path(file: &File) -> PathBuf { PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd())) }

/// Every directory opened without following links and anchored to its already
/// verified parent. Sticky root-owned directories permit private temp fixtures.
fn target(path: &Path, uid: u32, private_parent: bool) -> Result<(File, PathBuf)> {
    let bytes = path.as_os_str().as_bytes();
    ensure!(bytes.starts_with(b"/") && bytes[1..].split(|b| *b == b'/').all(|p| !p.is_empty() && p != b"." && p != b".."),
        "Checker paths must be absolute, canonical, and name a file");
    let name = path.file_name().context("Missing checker filename")?;
    let mut dir = File::open("/")?;
    for part in path.parent().unwrap().iter().skip(1) {
        dir = OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(fd_path(&dir).join(part)).context("Cannot open trusted checker directory")?;
        let meta = dir.metadata()?;
        ensure!((meta.uid() == 0 || meta.uid() == uid) && (meta.mode() & 0o022 == 0 || (meta.uid() == 0 && meta.mode() & 0o1000 != 0)),
            "Untrusted checker directory owner or mode");
    }
    let meta = dir.metadata()?;
    ensure!(!private_parent || meta.mode() & 0o7777 == 0o700, "Checker directory must be private (0700)");
    let entry = fd_path(&dir).join(name);
    Ok((dir, entry))
}

fn manifest(path: &Path) -> Result<(Manifest, Vec<u8>)> {
    let (dir, name) = target(path, unsafe { libc::geteuid() }, true)?;
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(name)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file() && meta.nlink() == 1 && meta.uid() == dir.metadata()?.uid() && meta.mode() & 0o7777 == 0o600,
        "Manifest must be a private (0600), singly linked regular file owned by its directory owner");
    ensure!(meta.len() <= MANIFEST_BYTES as u64, "Checker manifest too large");
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MANIFEST_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MANIFEST_BYTES, "Checker manifest too large");
    let manifest: Manifest = serde_json::from_slice(&bytes).context("Invalid checker manifest")?;
    ensure!(manifest.version == 1, "Unsupported checker manifest version");
    Ok((manifest, bytes))
}

/// Launcher reuse is safe only for the exact manifest bytes previously installed.
pub(crate) fn manifest_sha256(path: &Path) -> Result<String> {
    let (_, bytes) = manifest(path)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
struct Image { device: u64, inode: u64, ctime: i64, ctime_nsec: i64 }

impl From<Metadata> for Image {
    fn from(m: Metadata) -> Self { Self { device: m.dev(), inode: m.ino(), ctime: m.ctime(), ctime_nsec: m.ctime_nsec() } }
}

struct Endpoint {
    binding: Binding,
    key: [u8; 32],
    // Keep inode alive; a replacement cannot recycle its number.
    executable: File,
    image: Image,
}

impl Endpoint {
    fn open(binding: Binding) -> Result<(Enrollment, Self)> {
        ensure!(!binding.project_id.is_nil() && text(&binding.criteria), "Invalid checker project or criteria");
        ensure!((1..=128).contains(&binding.checker_id.len()) && binding.checker_id.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
            "Invalid checker ID");
        let key = signing_key(&binding.public_key_ed25519)?;
        let (dir, _) = target(&binding.socket, binding.peer_uid, true)?;
        ensure!(dir.metadata()?.uid() == binding.peer_uid, "Checker socket directory has wrong owner");
        let (_dir, name) = target(&binding.peer_executable, binding.peer_uid, false)?;
        let mut executable = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(name)?;
        let meta = executable.metadata()?;
        ensure!(meta.is_file() && (meta.uid() == 0 || meta.uid() == binding.peer_uid) && meta.mode() & 0o022 == 0 && meta.mode() & 0o111 != 0,
            "Untrusted checker executable");
        let mut magic = [0; 4];
        executable.read_exact(&mut magic)?;
        ensure!(&magic == b"\x7fELF", "Pin the checker process's native ELF executable, not a script");
        let image = Image::from(meta);
        // Stable tuple encoding; the ledger compares only this digest, never resolves a stored address.
        let authority = serde_json::to_vec(&("trackr.completion-check.authority.v1", &binding.socket, binding.peer_uid,
            &binding.peer_executable, image, &binding.public_key_ed25519))?;
        let enrollment = Enrollment { project_id: binding.project_id, goals_revision: binding.goals_revision,
            criteria: binding.criteria.clone(), checker_id: binding.checker_id.clone(), authority_sha256: format!("{:x}", Sha256::digest(authority)) };
        Ok((enrollment, Self { binding, key, executable, image }))
    }

    async fn connect(&self) -> Result<UnixStream> {
        let uid = self.binding.peer_uid;
        let (dir, name) = target(&self.binding.socket, uid, true)?;
        ensure!(dir.metadata()?.uid() == uid, "Checker socket directory has wrong owner");
        let inode = OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_NOFOLLOW).open(name)?;
        let meta = inode.metadata()?;
        ensure!(meta.file_type().is_socket() && meta.nlink() == 1 && meta.uid() == uid && meta.mode() & 0o7777 == 0o600,
            "Invalid private checker socket");
        let stream = UnixStream::connect(fd_path(&inode)).await?;
        let credentials = stream.peer_cred()?;
        ensure!(credentials.uid() == uid, "Wrong checker peer UID");
        let pid = credentials.pid().filter(|n| *n > 0).context("Missing checker peer PID")?;
        // Linux SO_PEERPIDFD identifies the original peer even if its numeric PID is recycled.
        let mut fd = -1i32;
        let mut len = std::mem::size_of_val(&fd) as libc::socklen_t;
        // SAFETY: kernel receives the size and address of a writable int. On success caller owns the descriptor.
        let rc = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, 77, (&mut fd as *mut i32).cast(), &mut len) };
        ensure!(rc == 0 && fd >= 0, "Cannot authenticate checker pidfd");
        let peer = unsafe { OwnedFd::from_raw_fd(fd) };
        ensure!(len as usize == std::mem::size_of_val(&fd), "Invalid checker pidfd");
        ensure!(Image::from(self.executable.metadata()?) == self.image && Image::from(fs::metadata(format!("/proc/{pid}/exe"))?) == self.image,
            "Wrong checker executable");
        let mut poll = libc::pollfd { fd: peer.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        ensure!(unsafe { libc::poll(&mut poll, 1, 0) } == 0, "Checker exited during authentication");
        Ok(stream)
    }
}

#[derive(Clone, Default)]
pub struct Registry(Arc<HashMap<Uuid, Endpoint>>);

impl Registry {
    /// The service calls this once, after migration and before any actor/recovery starts.
    /// Even an absent manifest must pass durable enrollment comparison.
    pub(crate) fn enroll_startup(database: &Path) -> Result<Self> {
        let expected = std::env::var_os("TRACKR_COMPLETION_CHECKS_SHA256");
        let bindings = match std::env::var_os(MANIFEST_ENV) {
            Some(path) => {
                let (manifest, bytes) = manifest(Path::new(&path))?;
                if let Some(expected) = expected {
                    let expected = decode_hex::<32>(expected.to_str().context("Invalid checker manifest digest")?)?;
                    let actual: [u8; 32] = Sha256::digest(bytes).into();
                    ensure!(expected == actual, "Checker manifest differs from launch authority");
                }
                manifest.bindings
            }
            None => {
                ensure!(expected.is_none(), "Checker manifest digest requires an explicit manifest");
                Vec::new()
            }
        };
        let mut sockets = HashSet::with_capacity(bindings.len());
        for b in &bindings { ensure!(sockets.insert(&b.socket), "Duplicate checker socket"); }
        drop(sockets);
        let mut endpoints = HashMap::with_capacity(bindings.len());
        let mut enrollments = Vec::with_capacity(bindings.len());
        for binding in bindings {
            let (record, endpoint) = Endpoint::open(binding)?;
            ensure!(endpoints.insert(record.project_id, endpoint).is_none(), "Duplicate checker project");
            enrollments.push(record);
        }
        enroll(database, &enrollments)?;
        Ok(Self(Arc::new(endpoints)))
    }

    /// Dropping this future closes its sole client connection. Never spawn, launch a checker,
    /// open an artifact, or retry here. Only the scheduler owns retry and settlement.
    pub async fn check(&self, request: &CheckRequest) -> Result<(Verdict, String)> {
        let endpoint = self.0.get(&request.project_id).context("No installed checker for this project")?;
        ensure!(request.goals_revision == endpoint.binding.goals_revision && request.checker_id == endpoint.binding.checker_id
            && request.criteria == endpoint.binding.criteria, "Check request does not match installation authority");
        ensure!(!request.check_id.is_nil() && text(&request.graph_scope) && crate::types::is_sha256(&request.candidate_sha256),
            "Invalid check scope");
        let frame = serde_json::to_vec(&Frame { version: 1, operation: "check", request })?;
        ensure!(frame.len() <= FRAME_BYTES, "Checker request too large");
        tokio::time::timeout(DEADLINE, async {
            let mut stream = endpoint.connect().await?;
            stream.write_all(&frame).await?;
            stream.shutdown().await?;
            let mut bytes = Vec::new();
            stream.take(FRAME_BYTES as u64 + 1).read_to_end(&mut bytes).await?;
            verify_reply(&bytes, request, &frame, &endpoint.key)
        }).await.context("Checker deadline exceeded")?
    }
}

fn signed_message(frame: &[u8], verdict: Verdict, findings: &str) -> Vec<u8> {
    let parts = [frame, verdict.as_bytes(), findings.as_bytes()];
    let mut msg = Vec::with_capacity(SIGNATURE_DOMAIN.len() + parts.iter().map(|p| p.len() + 4).sum::<usize>());
    msg.extend_from_slice(SIGNATURE_DOMAIN);
    for p in parts { msg.extend_from_slice(&(p.len() as u32).to_be_bytes()); msg.extend_from_slice(p); }
    msg
}

fn verify_reply(bytes: &[u8], request: &CheckRequest, frame: &[u8], key: &[u8; 32]) -> Result<(Verdict, String)> {
    ensure!(bytes.len() <= FRAME_BYTES, "Checker reply too large");
    let reply: Reply = serde_json::from_slice(bytes).map_err(|_| anyhow!("Invalid checker reply"))?;
    ensure!(reply.version == 1 && &reply.request == request && text(&reply.findings), "Wrong checker reply scope or findings");
    let signature = decode_hex::<64>(&reply.signature_ed25519)?;
    UnparsedPublicKey::new(&ED25519, key).verify(&signed_message(frame, reply.verdict, &reply.findings), &signature)
        .map_err(|_| anyhow!("Checker signature rejected"))?;
    Ok((reply.verdict, reply.findings))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::{rand::SystemRandom, signature::{Ed25519KeyPair, KeyPair}};
    use serde_json::json;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn weak_ed25519_authorities_are_not_enrollable() {
        for y in ["00".repeat(32), format!("01{}", "00".repeat(31)), "ff".repeat(32),
            "26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc85".into()] {
            assert!(signing_key(&y).is_err());
        }
    }

    #[test]
    fn signed_reply_binds_every_byte_of_request_and_outcome() {
        let k = Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap().as_ref()).unwrap();
        let key = k.public_key().as_ref().try_into().unwrap();
        let req = CheckRequest { check_id: Uuid::new_v4(), project_id: Uuid::new_v4(), goals_revision: 2,
            criteria: "review".into(), checker_id: "analysis".into(), candidate_sha256: "7f".repeat(32), graph_scope: "f0".into(), play_generation: 4 };
        let frame = serde_json::to_vec(&Frame { version: 1, operation: "check", request: &req }).unwrap();
        let signature: String = k.sign(&signed_message(&frame, Verdict::Failed, "failed readback")).as_ref().iter().map(|b| format!("{b:02x}")).collect();
        let reply = json!({"version":1, "request":req, "verdict":"failed", "findings":"failed readback", "signature_ed25519":signature});
        let check = |value: &serde_json::Value| verify_reply(&serde_json::to_vec(value).unwrap(), &req, &frame, key);
        assert_eq!(check(&reply).unwrap(), (Verdict::Failed, "failed readback".into()));
        for (field, change) in [("version", json!(2)), ("verdict", json!("passed")), ("findings",json!("replacement")),
            ("signature_ed25519",json!("FF".repeat(64))), ("extra",json!(false))] {
            let mut value = reply.clone(); value[field] = change; assert!(check(&value).is_err());
        }
        let mut stale = reply.clone(); stale["request"]["play_generation"] = json!(3); assert!(check(&stale).is_err());
        let mut current = req.clone(); current.check_id = Uuid::new_v4();
        let mut replay = reply; replay["request"] = json!(current);
        let frame = serde_json::to_vec(&Frame { version: 1, operation: "check", request: &current }).unwrap();
        assert!(verify_reply(&serde_json::to_vec(&replay).unwrap(), &current, &frame, key).is_err());
        assert!(verify_reply(&vec![b' '; FRAME_BYTES+1], &req, &frame, key).is_err());
    }

    #[test]
    fn manifests_require_private_canonical_path_and_strict_versioned_shape() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("manifest");
        fs::write(&path, br#"{"version":1,"bindings":[]}"#).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(manifest(&path).unwrap().0.bindings.is_empty());
        let alias = dir.path().join("alias"); symlink(&path, &alias).unwrap(); assert!(manifest(&alias).is_err());
        assert!(manifest(&dir.path().join("./manifest")).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap(); assert!(manifest(&path).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        for bad in [r#"{"version":2,"bindings":[]}"#,r#"{"version":1,"bindings":[],"allow":true}"#,r#"{"version":1,"bindings":[],"bindings":[]}"#] {
            fs::write(&path, bad).unwrap(); assert!(manifest(&path).is_err());
        }
    }
}

#[cfg(test)]
mod socket_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn private_peer_identity_and_total_reply_deadline() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("checker.sock");
        let listener = UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
        let request = CheckRequest {
            check_id: Uuid::new_v4(), project_id: Uuid::new_v4(), goals_revision: 1,
            criteria: "measure".into(), checker_id: "fixture".into(),
            candidate_sha256: "12".repeat(32), graph_scope: "current".into(), play_generation: 3,
        };
        let binding = Binding {
            project_id: request.project_id, goals_revision: 1,
            checker_id: request.checker_id.clone(), criteria: request.criteria.clone(), socket: path.clone(),
            peer_uid: unsafe { libc::geteuid() }, peer_executable: std::env::current_exe().unwrap(),
            public_key_ed25519: "00".repeat(32),
        };
        let executable = File::open("/proc/self/exe").unwrap();
        let image = Image::from(executable.metadata().unwrap());
        let mut endpoint = Endpoint { binding, key: [0; 32], executable, image };
        assert!(endpoint.connect().await.is_err(), "must not send requests to a public socket");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        endpoint.image.inode ^= 1;
        assert!(endpoint.connect().await.is_err(), "peer must match startup executable");
        let (mut rejected, _) = listener.accept().await.unwrap();
        let mut buf = [0; 1];
        assert_eq!(rejected.read(&mut buf).await.unwrap(), 0, "no disclosure before authentication");
        endpoint.image = image;

        let project = request.project_id;
        let registry = Registry(Arc::new(HashMap::from([(project, endpoint)])));
        let client = tokio::spawn(async move { registry.check(&request).await });
        let (mut stalled, _) = listener.accept().await.unwrap();
        let mut wire = Vec::new();
        stalled.read_to_end(&mut wire).await.unwrap();
        let envelope: serde_json::Value = serde_json::from_slice(&wire).unwrap();
        assert_eq!(envelope["request"]["project_id"], project.to_string());
        assert_eq!(envelope["operation"], "check");
        // Keep server write half open. A partial reply without EOF must not settle.
        stalled.write_all(b"{").await.unwrap();
        tokio::time::pause();
        tokio::time::advance(DEADLINE + Duration::from_millis(1)).await;
        assert!(client.await.unwrap().unwrap_err().to_string().contains("deadline"));
    }
}
