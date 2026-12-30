//! Backend-only custody. Nothing secret enters the launch wrapper, runtime
//! ledger, ready receipt, journal, environment, or public API. A retained key
//! is not an agent registry: only an already-proved ledger root may load it.
use super::*;
use ring::{rand::{SecureRandom, SystemRandom}, signature::{Ed25519KeyPair, KeyPair}};
use std::{fs::File, io, os::{fd::AsRawFd, unix::fs::FileExt}};

pub(super) const VERSION: &str = "trackr.context-reconnect/1";
// Fixed-size private binary record: seed, scoped commitment, last published
// socket inodes (device + inode). No user-controlled paths or serialized key.
const SEED: usize = 32;
const HEADER: usize = SEED + 32;
const LENGTH: usize = HEADER + 3 * 16;

pub(in crate::executor) struct LaunchKey {
    seed: [u8; SEED],
    pair: Ed25519KeyPair,
}
impl LaunchKey {
    pub(in crate::executor) fn generate() -> Result<Self> {
        let mut seed = [0; SEED];
        SystemRandom::new().fill(&mut seed).map_err(|_| UNAVAILABLE)?;
        let pair = Ed25519KeyPair::from_seed_unchecked(&seed).map_err(|_| UNAVAILABLE)?;
        Ok(Self { seed, pair })
    }
    pub(super) fn verify_key(&self) -> String { hex(self.pair.public_key().as_ref()) }
}
fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(2 * bytes.len());
    for &b in bytes { out.push(DIGITS[(b >> 4) as usize] as char); out.push(DIGITS[(b & 15) as usize] as char); }
    out
}

#[derive(Clone, Copy)]
pub(super) enum Endpoint { Owner, Sample, Rekey }
impl Endpoint {
    pub(super) fn name(self) -> &'static str {
        match self { Self::Owner => "owner-context.sock", Self::Sample => "owner-sample.sock", Self::Rekey => "ctx-rekey.sock" }
    }
    pub(super) fn staging(self) -> &'static str {
        match self { Self::Owner => ".owner.new", Self::Sample => ".sample.new", Self::Rekey => ".rekey.new" }
    }
    fn offset(self) -> u64 { (HEADER + 16 * self as usize) as u64 }
}

// Pin the final private directory descriptor; a symlink cannot redirect an
// open, unlink, or flock. Separate even two DB inodes in the same directory.
struct KeyPath { directory: File, location: PathBuf, database: PathBuf, database_inode: (u64,u64), runtime: Uuid }
impl KeyPath {
    fn open(database: &Path, runtime: Uuid, create: bool) -> io::Result<Self> {
        let database = fs::canonicalize(database)?;
        let m = fs::metadata(&database)?;
        let database_inode = (m.dev(),m.ino());
        let path = database.with_file_name(format!(".trackr-context-{:x}-{:x}", m.dev(), m.ino()));
        if create {
            match DirBuilder::new().mode(0o700).create(&path) {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e), _ => (),
            }
        }
        let directory = OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(&path)?;
        let m = directory.metadata()?;
        if m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o7777 != 0o700 { return Err(io::ErrorKind::PermissionDenied.into()); }
        Ok(Self { directory, location: path, database, database_inode, runtime })
    }
    fn path(&self) -> PathBuf { PathBuf::from(format!("/proc/self/fd/{}/{}", self.directory.as_raw_fd(), self.runtime.simple())) }
    fn lock(&self, create: bool) -> Sample<File> {
        let file = OpenOptions::new().read(true).write(true).create_new(create).mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(self.path()).map_err(|_| UNAVAILABLE)?;
        if !self.matches(&file) || unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 { return Err(UNAVAILABLE); }
        Ok(file)
    }
    fn matches(&self, file: &File) -> bool {
        let Ok(m) = file.metadata() else { return false };
        let Ok(d) = self.directory.metadata() else { return false };
        m.is_file() && m.nlink() == 1 && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o7777 == 0o600
            && fs::symlink_metadata(&self.location).is_ok_and(|p| (p.dev(),p.ino()) == (d.dev(),d.ino()) && p.mode() & 0o7777 == 0o700)
            && fs::symlink_metadata(self.path()).is_ok_and(|p| p.dev() == m.dev() && p.ino() == m.ino())
    }
    fn remove(&self, file: &File) { if self.matches(file) { let _ = fs::remove_file(self.path()); } }
}

pub(super) fn present(database: &Path, runtime: Uuid) -> bool {
    KeyPath::open(database, runtime, false).is_ok_and(|p| fs::symlink_metadata(p.path()).is_ok_and(|m| m.is_file()))
}
pub(super) fn retire_unheld(database: &Path, runtime: Uuid) {
    if let Ok(path) = KeyPath::open(database, runtime, false) && let Ok(file) = path.lock(false) { path.remove(&file); }
}

fn scope(path: &KeyPath, agent: &SpaceAgent, instance: Uuid, inputs: bool, public_key: &[u8]) -> Sample<[u8; 32]> {
    let dir = fs::symlink_metadata(&agent.directory).map_err(|_| STALE)?;
    if !dir.is_dir() || dir.uid() != unsafe { libc::geteuid() } || dir.mode() & 0o7777 != 0o700 { return Err(STALE); }
    let id = agent.runtime.as_ref().ok_or(STALE)?;
    if agent.phase != RuntimePhase::Running || id.occupancy_id.is_none_or(|u| u.is_nil()) || agent.root.is_none() { return Err(STALE); }
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, &(VERSION, (&path.database, path.database_inode), id, (&agent.workspace, &agent.tab, &agent.pane, &agent.terminal),
        (&agent.cwd, &agent.directory, &agent.extension, dir.dev(), dir.ino()), (&agent.shell, &agent.root),
        (&agent.session, &agent.session_file, instance), inputs, public_key)).map_err(|_| STALE)?;
    Ok(hash.finalize().into())
}

// A bridge reload can publish a new receipt without replacing OMP or its
// journal. Recover the original enrollment only if it still opens the full
// launch commitment; matching question registrations alone confer no authority.
fn original_enrollment(
    path: &KeyPath, agent: &SpaceAgent, receipt: Uuid, inputs: bool, public_key: &[u8], commitment: [u8; 32],
) -> Sample<Uuid> {
    if scope(path, agent, receipt, inputs, public_key)? == commitment { return Ok(receipt); }
    let session = agent.session.as_deref().ok_or(STALE)?;
    let journal = agent.session_file.as_deref().and_then(Path::to_str).ok_or(STALE)?;
    let db = Connection::open_with_flags(&path.database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| UNAVAILABLE)?;
    let mut query = db.prepare(
        "SELECT original.instance_id FROM question_sessions original
         JOIN question_sessions reported ON reported.instance_id=?1 AND reported.session_id=original.session_id
         WHERE original.session_id=?2 AND original.active=0 AND original.instance_id!=reported.instance_id
         AND json_extract(original.snapshot,'$.session_file')=?3
         AND json_extract(reported.snapshot,'$.session_file')=?3",
    ).map_err(|_| UNAVAILABLE)?;
    let mut buffer = Uuid::encode_buffer();
    let receipt: &str = receipt.hyphenated().encode_lower(&mut buffer);
    let mut rows = query.query(params![receipt, session, journal]).map_err(|_| UNAVAILABLE)?;
    while let Some(row) = rows.next().map_err(|_| UNAVAILABLE)? {
        let Ok(instance) = Uuid::parse_str(row.get_ref(0).map_err(|_| UNAVAILABLE)?.as_str().map_err(|_| UNAVAILABLE)?) else { continue };
        if scope(path, agent, instance, inputs, public_key)? == commitment { return Ok(instance); }
    }
    Err(STALE)
}

pub(super) struct Lease {
    path: KeyPath, file: File, pair: Ed25519KeyPair, commitment: [u8; 32], header_hash: [u8;32],
    root: ProcessIdentity, session: String, enrollment: Uuid, pub(super) receipt_enrollment: Uuid,
}
impl Lease {
    pub(super) fn open(database: &Path, agent: &SpaceAgent, instance: Uuid, inputs: bool, launch: Option<(&LaunchKey,(u64,u64))>) -> Sample<Self> {
        let root = agent.root.clone().ok_or(STALE)?;
        let session = agent.session.clone().ok_or(STALE)?;
        let path = KeyPath::open(database, agent.runtime.as_ref().ok_or(STALE)?.id, launch.is_some()).map_err(|_| UNAVAILABLE)?;
        let file = path.lock(launch.is_some())?;
        let result = (|| {
            let mut record = [0u8; LENGTH];
            if let Some((key,(dev,ino))) = launch {
                record[..SEED].copy_from_slice(&key.seed);
                record[SEED..HEADER].copy_from_slice(&scope(&path, agent, instance, inputs, key.pair.public_key().as_ref())?);
                record[HEADER..HEADER+8].copy_from_slice(&dev.to_le_bytes());
                record[HEADER+8..HEADER+16].copy_from_slice(&ino.to_le_bytes());
                file.write_all_at(&record, 0).and_then(|_| file.sync_data()).map_err(|_| UNAVAILABLE)?;
            } else {
                if file.metadata().map_err(|_| UNAVAILABLE)?.len() != LENGTH as u64 { return Err(UNAVAILABLE); }
                file.read_exact_at(&mut record, 0).map_err(|_| UNAVAILABLE)?;
            }
            let pair = Ed25519KeyPair::from_seed_unchecked(&record[..SEED]).map_err(|_| UNAVAILABLE)?;
            let commitment: [u8;32] = record[SEED..HEADER].try_into().unwrap();
            let enrollment = if launch.is_some() { instance } else {
                original_enrollment(&path, agent, instance, inputs, pair.public_key().as_ref(), commitment)?
            };
            Ok((pair, commitment, Sha256::digest(&record[..HEADER]).into(), enrollment))
        })();
        if launch.is_some() && result.is_err() { path.remove(&file); }
        let (pair, commitment, header_hash, enrollment) = result?;
        Ok(Self { pair, commitment, header_hash, path, file, root, session, enrollment, receipt_enrollment: instance })
    }
    pub(super) fn current(&self) -> bool {
        let mut header = [0;HEADER];
        self.path.matches(&self.file) && self.file.metadata().is_ok_and(|m| m.len() == LENGTH as u64)
            && self.file.read_exact_at(&mut header,0).is_ok() && <[u8;32]>::from(Sha256::digest(header)) == self.header_hash
    }
    pub(super) fn enrolled(&self, agent: &SpaceAgent, inputs: bool) -> bool {
        scope(&self.path, agent, self.enrollment, inputs, self.pair.public_key().as_ref()).ok() == Some(self.commitment)
    }
    pub(super) fn retire(&self) { self.path.remove(&self.file); }
    pub(super) fn record(&self, endpoint: Endpoint, node: (u64, u64)) -> Sample<()> {
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&node.0.to_le_bytes()); bytes[8..].copy_from_slice(&node.1.to_le_bytes());
        self.file.write_all_at(&bytes, endpoint.offset()).map_err(|_| UNAVAILABLE)
    }
    /// Only a dead, recorded socket in the enrolled private directory may be
    /// reclaimed. Unknown files, symlinks and live neighbours fail closed.
    pub(super) fn reclaim(&self, directory: &Path) -> Sample<()> {
        for endpoint in [Endpoint::Owner, Endpoint::Sample, Endpoint::Rekey] {
            let mut bytes = [0; 16];
            self.file.read_exact_at(&mut bytes, endpoint.offset()).map_err(|_| UNAVAILABLE)?;
            let inode = (u64::from_le_bytes(bytes[..8].try_into().unwrap()), u64::from_le_bytes(bytes[8..].try_into().unwrap()));
            for name in [endpoint.name(), endpoint.staging()] {
                let path = directory.join(name);
                let m = match fs::symlink_metadata(&path) {
                    Ok(m) => m, Err(e) if e.kind() == io::ErrorKind::NotFound => continue, Err(_) => return Err(UNAVAILABLE),
                };
                if !m.file_type().is_socket() || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o7777 != 0o600
                    || m.nlink() != 1 || (m.dev(),m.ino()) != inode { return Err(STALE); }
                let probe = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None).map_err(|_| UNAVAILABLE)?;
                probe.set_nonblocking(true).map_err(|_| UNAVAILABLE)?;
                let address = socket2::SockAddr::unix(&path).map_err(|_| UNAVAILABLE)?;
                if !probe.connect(&address).is_err_and(|e| e.raw_os_error() == Some(libc::ECONNREFUSED)) { return Err(STALE); }
                drop(SocketFile { path, inode });
            }
        }
        Ok(())
    }
    pub(super) fn reply(&self, nonce: &Challenge, question_instance: Uuid) -> Sample<Vec<u8>> {
        let backend = ProcessIdentity::read(std::process::id()).ok_or(STALE)?;
        let body = serde_json::to_vec(&(VERSION, nonce.nonce.as_str(), &self.session, question_instance, self.root.pid,
            self.root.start_ticks().ok_or(STALE)?.to_string(), backend.pid, backend.start_ticks().ok_or(STALE)?.to_string())).map_err(|_| INVALID)?;
        let sig = self.pair.sign(&body);
        let mut reply = serde_json::to_vec(&json!({"v":VERSION,"signature":hex(sig.as_ref())})).map_err(|_| INVALID)?;
        reply.push(b'\n'); Ok(reply)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Challenge { v: String, nonce: String }
impl Challenge {
    pub(super) fn parse(bytes: &[u8]) -> Sample<Self> {
        let challenge: Self = serde_json::from_slice(bytes).map_err(|_| INVALID)?;
        if challenge.v != VERSION || challenge.nonce.len() != 64
            || !challenge.nonce.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)) { return Err(INVALID); }
        Ok(challenge)
    }
}
