//! Native authority comes from the installation, never from a request or a stored binding.
//! The launcher witnesses each peer before backend activation. A replacement peer cannot
//! inherit that authority, even with the same executable or socket name.
use std::{env, fs, io, os::unix::fs::MetadataExt, path::{Path, PathBuf}, sync::{Arc, LazyLock, OnceLock}};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub(crate) const ENV: &str = "TRACKR_NATIVE_SOURCES_V1";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceDescriptor {
    pub(crate) endpoint: String,
    pub(crate) herdr: PathBuf,
    pub(crate) sha256: String,
    pub(crate) incarnation: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceProfile {
    pub(crate) version: u8,
    pub(crate) legacy: SourceDescriptor,
    pub(crate) private_editor: SourceDescriptor,
}

impl SourceProfile {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.version != 1 || self.legacy.endpoint == self.private_editor.endpoint
            || self.legacy.incarnation == self.private_editor.incarnation {
            return Err("source_coexistence requires version 1 and two distinct native endpoints and process incarnations".into());
        }
        for d in [&self.legacy, &self.private_editor] {
            for path in [Path::new(&d.endpoint), d.herdr.as_path()] {
                // Do not stat the other source here: unavailability of one must never
                // invalidate observations already authorized on the other.
                if !path.is_absolute() || path.components().collect::<PathBuf>().as_os_str() != path.as_os_str()
                    || path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
                    return Err("source paths must be absolute and normalized".into());
                }
            }
            let mut parts = d.incarnation.split(':');
            let valid_boot = parts.next().and_then(|s| uuid::Uuid::parse_str(s).ok()).is_some_and(|u| !u.is_nil());
            if !valid_boot || parts.next().and_then(|s| s.parse::<u32>().ok()).is_none_or(|n| n == 0)
                || parts.next().and_then(|s| s.parse::<u64>().ok()).is_none_or(|n| n == 0) || parts.next().is_some() {
                return Err("missing or invalid native process incarnation".into());
            }
            if d.sha256.len() != 64 || !d.sha256.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)) {
                return Err("each native source requires its lowercase SHA-256".into());
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role { Legacy, PrivateEditor }

// An executing Linux ELF is immutable while executing. Include change time and size
// to invalidate the cached digest on replacement or permission changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp { device: u64, inode: u64, change_seconds: i64, change_nanos: i64, size: u64 }
impl From<&fs::Metadata> for FileStamp {
    fn from(m: &fs::Metadata) -> Self {
        Self { device: m.dev(), inode: m.ino(), change_seconds: m.ctime(), change_nanos: m.ctime_nsec(), size: m.len() }
    }
}

#[derive(Debug)]
pub(crate) struct Registry { profile: SourceProfile, legacy: OnceLock<FileStamp>, private_editor: OnceLock<FileStamp> }
impl Registry {
    fn new(profile: SourceProfile) -> Self {
        Self { profile, legacy: OnceLock::new(), private_editor: OnceLock::new() }
    }
    pub(crate) fn descriptor(&self, role: Role) -> &SourceDescriptor {
        match role { Role::Legacy => &self.profile.legacy, Role::PrivateEditor => &self.profile.private_editor }
    }
    pub(crate) fn role(&self, endpoint: &str) -> Option<Role> {
        [Role::Legacy, Role::PrivateEditor].into_iter().find(|r| self.descriptor(*r).endpoint == endpoint)
    }
    pub(crate) fn verify(&self, role: Role, pid: u32, uid: u32, incarnation: &str) -> io::Result<()> {
        let descriptor = self.descriptor(role);
        let denied = || io::Error::new(io::ErrorKind::PermissionDenied, "native source peer does not match installation authority");
        if uid != unsafe { libc::geteuid() } || descriptor.incarnation != incarnation { return Err(denied()); }
        let mut exe = fs::File::open(format!("/proc/{pid}/exe"))?;
        let stamp = FileStamp::from(&exe.metadata()?);
        if stamp != FileStamp::from(&fs::metadata(&descriptor.herdr)?) { return Err(denied()); }
        let cache = match role { Role::Legacy => &self.legacy, Role::PrivateEditor => &self.private_editor };
        if let Some(verified) = cache.get() {
            return if *verified == stamp { Ok(()) } else { Err(denied()) };
        }
        let mut digest = Sha256::new();
        io::copy(&mut exe, &mut digest)?;
        if format!("{:x}", digest.finalize()) != descriptor.sha256 || FileStamp::from(&exe.metadata()?) != stamp { return Err(denied()); }
        if *cache.get_or_init(|| stamp) != stamp { return Err(denied()); }
        Ok(())
    }
}

/// Physically absent configuration is the existing single-source contract. A present
/// but invalid configuration is a permanent refusal, not a route back to CLI discovery.
#[derive(Clone, Debug)]
pub(crate) enum Authority { Single, Pair(Arc<Registry>), Invalid(Arc<str>) }
impl Authority {
    pub(crate) fn installation() -> Self {
        static INSTALLATION: LazyLock<Authority> = LazyLock::new(|| Authority::load());
        INSTALLATION.clone()
    }
    fn load() -> Self {
        match env::var(ENV) {
            Err(env::VarError::NotPresent) => Self::Single,
            Err(_) => Self::Invalid("native source configuration must be UTF-8".into()),
            Ok(raw) => match serde_json::from_str::<SourceProfile>(&raw).map_err(|e| e.to_string()).and_then(|profile| {
                profile.validate()?;
                Ok(Registry::new(profile))
            }) {
                Ok(registry) => Self::Pair(Arc::new(registry)),
                Err(e) => Self::Invalid(e.into()),
            },
        }
    }
    #[cfg(test)]
    pub(crate) fn test_pair(legacy: &str, private: &str) -> Self {
        let exe = env::current_exe().unwrap();
        static DIGEST: LazyLock<String> = LazyLock::new(|| {
            let mut hash = Sha256::new();
            io::copy(&mut fs::File::open(env::current_exe().unwrap()).unwrap(), &mut hash).unwrap();
            format!("{:x}", hash.finalize())
        });
        let source = |endpoint: &str| SourceDescriptor { endpoint:endpoint.into(), herdr:exe.clone(), sha256:DIGEST.clone(),
            incarnation:crate::process::ProcessIdentity::read(std::process::id()).unwrap().incarnation().unwrap() };
        Self::Pair(Arc::new(Registry::new(SourceProfile {version:1, legacy:source(legacy), private_editor:source(private)})))
    }
}

/// Synchronous admission paths run under SQLite transactions. Never block on the
/// listener backlog and never send a native request to test a stale binding.
pub(crate) fn verify_ready_endpoint(endpoint: &str, incarnation: &str) -> io::Result<()> {
    let registry = match Authority::installation() {
        Authority::Single => return Ok(()),
        Authority::Invalid(e) => return Err(io::Error::new(io::ErrorKind::InvalidInput, e.to_string())),
        Authority::Pair(registry) => registry,
    };
    verify_listener(&registry, endpoint, incarnation)
}

fn verify_listener(registry: &Registry, endpoint: &str, incarnation: &str) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let denied = || io::Error::new(io::ErrorKind::PermissionDenied, "Unverified workspace source");
    let role = registry.role(endpoint).ok_or_else(denied)?;
    if registry.descriptor(role).incarnation != incarnation
        || fs::canonicalize(endpoint)?.as_os_str() != std::ffi::OsStr::new(endpoint) {
        return Err(denied());
    }
    let peer = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    peer.set_nonblocking(true)?;
    peer.connect(&socket2::SockAddr::unix(endpoint)?)?;
    let mut cred = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: SO_PEERCRED writes into the supplied buffer; only read a complete result.
    if unsafe { libc::getsockopt(peer.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, cred.as_mut_ptr().cast(), &mut size) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if size as usize != std::mem::size_of::<libc::ucred>() { return Err(denied()); }
    let cred = unsafe { cred.assume_init() };
    let pid: u32 = cred.pid.try_into().map_err(|_| denied())?;
    let current = crate::process::ProcessIdentity::read(pid).and_then(|p| p.incarnation()).ok_or_else(denied)?;
    registry.verify(role, pid, cred.uid, &current)
}

/// A DB can veto a changed installation policy, never introduce a socket.
/// Schema 3 intentionally prevents older single-source backends from opening
/// an enrolled database and treating the other endpoint as missing.
pub(crate) fn database_policy(
    db: &rusqlite::Connection, version: i32, authority: &Authority, offline_check: bool,
    allow_enrollment: bool,
) -> Result<(), crate::store::StoreError> {
    use crate::store::StoreError::ProjectConflict;
    let marked: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='native_source_policy')",
        [], |r| r.get(0),
    )?;
    if marked != (version == 3) {
        return Err(ProjectConflict("Native source policy/schema inconsistency. No recovery or downgrade performed.".into()));
    }
    let saved: Option<String> = if marked {
        Some(db.query_row("SELECT endpoint_roles_sha256 FROM native_source_policy WHERE id=1", [], |r| r.get(0))?)
    } else { None };
    if offline_check { return Ok(()); } // integrity-only migration has no runtime authority
    let registry = match authority {
        Authority::Single if !marked => return Ok(()),
        Authority::Single => return Err(ProjectConflict("This database requires its configured legacy and private editor sources.".into())),
        Authority::Invalid(e) => return Err(ProjectConflict(e.to_string())),
        Authority::Pair(pair) => pair,
    };
    let pair = &registry.profile;
    let mut digest = Sha256::new();
    digest.update(b"trackr-native-endpoint-roles/1\0");
    digest.update(pair.legacy.endpoint.as_bytes());
    digest.update([0]);
    digest.update(pair.private_editor.endpoint.as_bytes());
    let expected = format!("{:x}", digest.finalize());
    if let Some(saved) = saved {
        if saved != expected { return Err(ProjectConflict("Installation source roles differ from the database enrollment.".into())); }
    } else {
        if !allow_enrollment {
            return Err(ProjectConflict("Offline recovery cannot enroll a new source configuration.".into()));
        }
        let foreign: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM project_workspace_bindings WHERE endpoint IS NOT NULL AND (endpoint != ?1 OR incarnation IS NOT ?2))",
            [&pair.legacy.endpoint, &pair.legacy.incarnation], |r| r.get(0),
        )?;
        if foreign { return Err(ProjectConflict("Existing bindings do not match the configured legacy endpoint and incarnation. Nothing was rebound.".into())); }
        for source in [&pair.legacy, &pair.private_editor] {
            verify_listener(registry, &source.endpoint, &source.incarnation)?;
        }
        db.execute_batch("CREATE TABLE native_source_policy(id INTEGER PRIMARY KEY CHECK(id=1),endpoint_roles_sha256 TEXT NOT NULL CHECK(length(endpoint_roles_sha256)=64))")?;
        db.execute("INSERT INTO native_source_policy VALUES(1,?1)", [expected])?;
        db.pragma_update(None, "user_version", 3)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn loss_or_swap_of_configuration_cannot_downgrade_enrolled_db() {
        let mut db = Connection::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a"); let b = dir.path().join("b");
        let _legacy = std::os::unix::net::UnixListener::bind(&a).unwrap();
        let _private = std::os::unix::net::UnixListener::bind(&b).unwrap();
        let (a, b) = (a.to_str().unwrap(), b.to_str().unwrap());
        db.execute_batch("PRAGMA user_version=2; CREATE TABLE project_workspace_bindings(endpoint TEXT,incarnation TEXT);").unwrap();
        let incarnation = crate::process::ProcessIdentity::read(std::process::id()).unwrap().incarnation().unwrap();
        db.execute("INSERT INTO project_workspace_bindings VALUES(?1,?2)", [a, &incarnation]).unwrap();
        let correct = Authority::test_pair(a, b);
        let swapped = Authority::test_pair(b, a);
        let tx = db.transaction().unwrap();
        assert!(database_policy(&tx, 2, &swapped, false, true).is_err());
        database_policy(&tx, 2, &correct, false, true).unwrap();
        tx.commit().unwrap();
        assert_eq!(db.query_row("PRAGMA user_version", [], |r| r.get::<_,i64>(0)).unwrap(), 3);
        assert!(database_policy(&db, 3, &Authority::Single, false, false).is_err());
        assert!(database_policy(&db, 3, &swapped, false, false).is_err());
        database_policy(&db, 3, &correct, false, false).unwrap();
        assert_eq!(db.query_row("SELECT endpoint FROM project_workspace_bindings", [], |r| r.get::<_,String>(0)).unwrap(), a);
    }

    #[test]
    fn refuses_reused_peer_name_wrong_birth_identity_and_unknown_endpoint() {
        let Authority::Pair(pair) = Authority::test_pair("/old", "/new") else { unreachable!() };
        let pid = std::process::id();
        let uid = unsafe { libc::geteuid() };
        let inc = &pair.profile.legacy.incarnation;
        pair.verify(Role::Legacy, pid, uid, inc).unwrap();
        assert!(pair.verify(Role::Legacy, pid, uid, "other-process").is_err());
        assert!(pair.verify(Role::Legacy, pid, uid.wrapping_add(1), inc).is_err());
        assert_eq!(pair.role("/database-nominated"), None);
        let mut wrong = pair.profile.clone();
        wrong.legacy.sha256 = "0".repeat(64);
        assert!(Registry::new(wrong).verify(Role::Legacy, pid, uid, inc).is_err());
    }
}
