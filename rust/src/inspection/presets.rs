//! Operator-selected archives are portable input, not credentials. Isolate full-session
//! and authored-category archives at both the checked directory and ZIP-member boundaries.
use super::owner::Error;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs::{self, DirBuilder, File, Metadata, OpenOptions},
    io::{self, BufReader, BufWriter, Write},
    os::{fd::AsRawFd, unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt}},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
};

const MAX_BYTES: u64 = 64 * 1024 * 1024;
const VERSION: u32 = 1;

#[derive(Clone, Copy)]
pub(super) enum Collection { Session, Category }

impl Collection {
    pub(super) fn dirname(self) -> &'static str {
        match self { Self::Session => "ContextPresets", Self::Category => "CategoryPresets" }
    }
    fn member(self) -> &'static str {
        match self { Self::Session => "context-preset.json", Self::Category => "category-preset.json" }
    }
    fn limit(self) -> u64 {
        // An entire validated owner document is <= 48 KiB. Leave room for the ZIP and envelope.
        match self { Self::Session => MAX_BYTES, Self::Category => 64 * 1024 }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<T> {
    version: u32,
    preset: T,
}

pub(super) fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 251 && name == name.trim()
        && !name.starts_with('.') && !name.contains(['/', '\\'])
        && !name.chars().any(char::is_control)
        && !name.as_bytes().last_chunk::<4>().is_some_and(|s| s.eq_ignore_ascii_case(b".zip"))
}

fn io_error(error: io::Error) -> Error {
    match error.raw_os_error() {
        Some(libc::ELOOP | libc::ENOTDIR) => Error::Invalid,
        Some(libc::EACCES | libc::EPERM) => Error::Denied,
        _ => Error::Unavailable,
    }
}

fn owned_private(meta: &Metadata) -> bool {
    meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0
}

fn private_file(meta: &Metadata) -> bool {
    meta.is_file() && meta.nlink() == 1 && owned_private(meta)
}

fn anchored(dir: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
}

fn open_dir(path: &Path, flags: i32) -> Result<File, Error> {
    OpenOptions::new().read(true).custom_flags(flags | libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path).map_err(io_error)
}

fn directory(workdir: &Path, collection: Collection) -> Result<File, Error> {
    let mut parts = workdir.components();
    if parts.next() != Some(Component::RootDir) { return Err(Error::Invalid); }
    // Pin each ancestor before opening the next. A check-then-open canonicalization
    // would allow a moved workdir or a substituted symlink to redirect the archive.
    // Traverse ancestors like ordinary pathname resolution: require search
    // permission, not directory-listing permission, on e.g. 0711 service roots.
    let mut dir = open_dir(Path::new("/"), libc::O_PATH)?;
    for part in parts {
        let Component::Normal(name) = part else { return Err(Error::Invalid); };
        dir = open_dir(&anchored(&dir).join(name), libc::O_PATH)?;
    }
    let path = anchored(&dir).join(collection.dirname());
    match DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(io_error(e)),
    }
    let result = open_dir(&path, 0)?;
    if !owned_private(&result.metadata().map_err(io_error)?) { return Err(Error::Denied); }
    Ok(result)
}

pub(super) fn ensure(workdir: &Path, collection: Collection) -> Result<(), Error> {
    directory(workdir, collection).map(drop)
}

pub(super) fn list(workdir: &Path, collection: Collection) -> Result<Vec<String>, Error> {
    let dir = directory(workdir, collection)?;
    let mut names = Vec::new();
    for entry in fs::read_dir(anchored(&dir)).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        let Ok(name) = entry.file_name().into_string() else { continue; };
        if !name.strip_suffix(".zip").is_some_and(valid_name) { continue; }
        match fs::symlink_metadata(entry.path()) {
            Ok(meta) if private_file(&meta) => names.push(name),
            Ok(_) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(io_error(e)),
        }
    }
    names.sort_unstable();
    Ok(names)
}

// Use the distro's ZIP implementation in isolated mode. It only sees two open
// streams, no workdir, user-supplied paths, shell, search path, or import hooks.
// Our ZIP profile is one stored regular file: no extraction, compression bomb,
// encryption, data descriptors, prefixes, extra records, or trailing bytes.
// The comment is a corruption check independent of CRC, NOT an authenticity claim.
const ZIP_CODEC: &str = r#"
import hashlib, os, stat, struct, sys, zipfile

name = sys.argv[3]
limit = int(sys.argv[2])
comment_prefix = b'sha256:'
comment_len = len(comment_prefix) + 64
central_len = 46 + len(name)
local_len = 30 + len(name)
tail_len = 22 + comment_len
max_payload = limit - local_len - central_len - tail_len

def require(condition):
    if not condition:
        raise ValueError('invalid preset')

def copy(src, dst, size_limit):
    digest = hashlib.sha256()
    size = 0
    while chunk := src.read(128 * 1024):
        size += len(chunk)
        require(size <= size_limit)
        dst.write(chunk)
        digest.update(chunk)
    return size, comment_prefix + digest.hexdigest().encode('ascii')

def save(src, dst):
    info = zipfile.ZipInfo(name)
    info.create_system = 3
    info.external_attr = (stat.S_IFREG | 0o600) << 16
    with zipfile.ZipFile(dst, 'w', allowZip64=False) as archive:
        with archive.open(info, 'w') as member:
            _, archive.comment = copy(src, member, max_payload)

def load(src, dst):
    size = os.fstat(src.fileno()).st_size
    require(local_len + central_len + tail_len < size <= limit)
    # Bound the central directory BEFORE ZipFile allocates one object per record.
    src.seek(-tail_len, os.SEEK_END)
    sig, disk, start, count, total, length, offset, comment = struct.unpack('<4s4H2IH', src.read(22))
    require((sig, disk, start, count, total, length, offset, comment) ==
            (b'PK\x05\x06', 0, 0, 1, 1, central_len, size-tail_len-central_len, comment_len))
    # zipfile finds the *last* end signature, and recognizes ZIP64 locators just
    # before it. Neither may be supplied via an unchecked comment or directory.
    comment_bytes = src.read(comment_len)
    require(comment_bytes.startswith(comment_prefix) and
            all(c in b'0123456789abcdef' for c in comment_bytes[len(comment_prefix):]))
    src.seek(-tail_len-len(name), os.SEEK_END)
    require(src.read(len(name)) == name.encode('ascii'))
    with zipfile.ZipFile(src, 'r', allowZip64=False) as archive:
        info, = archive.infolist()
        require(info.orig_filename == name and not info.flag_bits and
                info.compress_type == zipfile.ZIP_STORED and info.header_offset == 0 and
                info.file_size == info.compress_size == offset-local_len and
                not info.extra and not info.comment and info.create_system == 3 and
                info.external_attr == (stat.S_IFREG | 0o600) << 16)
        src.seek(0)
        require(src.read(local_len) == info.FileHeader())
        with archive.open(info, 'r') as member:
            actual, digest = copy(member, dst, info.file_size)
        require(actual == info.file_size and digest == archive.comment)

try:
    (save if sys.argv[1] == 'save' else load)(sys.stdin.buffer, sys.stdout.buffer)
    sys.stdout.buffer.flush()
except (ValueError, EOFError, struct.error, zipfile.BadZipFile, zipfile.LargeZipFile, NotImplementedError):
    sys.exit(2)
"#;

fn codec(action: &str, collection: Collection) -> Command {
    let mut cmd = Command::new("/usr/bin/python3");
    cmd.current_dir("/").env_clear().args(["-I", "-S", "-B", "-c", ZIP_CODEC, action])
        .arg(collection.limit().to_string()).arg(collection.member()).stderr(Stdio::null());
    cmd
}

fn completion(child: &mut std::process::Child) -> Result<(), Error> {
    match child.wait().map_err(io_error)?.code() {
        Some(0) => Ok(()), Some(2) => Err(Error::Invalid), _ => Err(Error::Unavailable),
    }
}

pub(super) struct StagedPreset {
    // Drop the temporary entry before closing the directory descriptor anchoring its path.
    tmp: tempfile::NamedTempFile,
    target: PathBuf,
    collection: Collection,
    dir: File,
}

impl StagedPreset {
    pub(super) fn publish(self) -> Result<(), Error> {
        match self.collection {
            // Session save intentionally replaces the directory entry, not its old inode.
            Collection::Session => self.tmp.persist(self.target),
            Collection::Category => self.tmp.persist_noclobber(self.target),
        }.map_err(|e| if e.error.kind() == io::ErrorKind::AlreadyExists { Error::Conflict } else { io_error(e.error) })?;
        self.dir.sync_all().map_err(|_| Error::Unknown)
    }
}

pub(super) fn stage<T: Serialize>(workdir: &Path, collection: Collection, name: &str, preset: &T) -> Result<StagedPreset, Error> {
    if !valid_name(name) { return Err(Error::Invalid); }
    let dir = directory(workdir, collection)?;
    let root = anchored(&dir);
    let target = root.join(format!("{name}.zip"));
    match fs::symlink_metadata(&target) {
        Ok(meta) if !private_file(&meta) => return Err(Error::Denied),
        Ok(_) if matches!(collection, Collection::Category) => return Err(Error::Conflict),
        Ok(_) => (),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(io_error(e)),
    }
    let tmp = tempfile::NamedTempFile::new_in(root).map_err(io_error)?;
    let mut child = codec("save", collection).stdin(Stdio::piped())
        .stdout(tmp.as_file().try_clone().map_err(io_error)?).spawn().map_err(io_error)?;
    let written = {
        let mut stream = BufWriter::new(child.stdin.take().expect("piped preset input"));
        serde_json::to_writer(&mut stream, &Envelope { version: VERSION, preset })
            .map_err(|_| Error::Unavailable).and_then(|_| stream.flush().map_err(io_error))
    };
    completion(&mut child)?;
    written?;
    tmp.as_file().sync_all().map_err(io_error)?;
    Ok(StagedPreset { dir, target, collection, tmp })
}

pub(super) fn load<T: DeserializeOwned>(workdir: &Path, collection: Collection, name: &str) -> Result<T, Error> {
    if !valid_name(name) { return Err(Error::Invalid); }
    let dir = directory(workdir, collection)?;
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(anchored(&dir).join(format!("{name}.zip"))).map_err(io_error)?;
    let meta = file.metadata().map_err(io_error)?;
    if !private_file(&meta) { return Err(Error::Denied); }
    if meta.len() > collection.limit() { return Err(Error::Invalid); }
    let mut child = codec("load", collection).stdin(file).stdout(Stdio::piped()).spawn().map_err(io_error)?;
    let parsed = serde_json::from_reader::<_, Envelope<T>>(BufReader::new(
        child.stdout.take().expect("piped preset output"),
    ));
    // No value leaves storage until both the ZIP checksum and SHA-256 have passed.
    let status = completion(&mut child);
    let envelope = parsed.map_err(|_| Error::Invalid)?;
    status?;
    if envelope.version != VERSION { return Err(Error::Invalid); }
    Ok(envelope.preset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::os::unix::fs::symlink;

    fn save(p: &Path, name: &str, value: &Value) -> Result<(), Error> {
        stage(p, Collection::Session, name, value)?.publish()
    }

    fn load(p: &Path, name: &str) -> Result<Value, Error> {
        super::load(p, Collection::Session, name)
    }

    fn zip(root: &Path, filename: &str) -> PathBuf {
        root.join("ContextPresets").join(filename)
    }

    #[test]
    fn standard_zip_round_trip_sorted_and_atomic_replacement() {
        let root = tempfile::tempdir().unwrap();
        let p = root.path();
        let original = json!({"history":[{"role":"user","content":"first"}],"notes":[]});
        save(p, "Beta", &original).unwrap();
        save(p, "Alpha ①", &original).unwrap();
        assert_eq!(list(p, Collection::Session).unwrap(), ["Alpha ①.zip", "Beta.zip"]);
        let archive = zip(p, "Alpha ①.zip");
        let old = File::open(&archive).unwrap();
        let new = json!({"history":[{"role":"assistant","content":"second"}]});
        // An owner revision conflict after ZIP staging must leave no private orphan or replacement.
        drop(stage(p, Collection::Session, "Alpha ①", &new).unwrap());
        assert_eq!(load(p, "Alpha ①").unwrap(), original);
        assert_eq!(fs::read_dir(zip(p, "")).unwrap().count(), 2);
        save(p, "Alpha ①", &new).unwrap();
        assert_eq!(load(p, "Alpha ①").unwrap(), new);
        assert_eq!(load(p, "Beta").unwrap(), original);
        assert_eq!(fs::metadata(zip(p, "")).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&archive).unwrap().mode() & 0o777, 0o600);
        // An independent standard reader, and an already-open reader of the old
        // inode, see a complete interoperable archive rather than an in-place edit.
        assert!(Command::new("/usr/bin/python3").current_dir("/").env_clear()
            .args(["-I", "-S", "-c", r#"
import json, sys, zipfile
with zipfile.ZipFile(sys.stdin.buffer) as z:
    assert z.namelist() == ['context-preset.json']
    data = json.loads(z.read(z.namelist()[0]))
    assert data['version'] == 1
    assert data['preset']['history'][0]['content'] == 'first'
"#]).stdin(old).status().unwrap().success());
    }

    #[test]
    fn rejects_unsafe_names_workdirs_and_links() {
        let root = tempfile::tempdir().unwrap();
        let p = root.path();
        let value = json!({"history":[]});
        for name in ["", ".", "..", ".hidden", "foo.zip", "a.ZIP", "../x", "/a", "x\\y", "x\n", "a\0b"] {
            assert!(!valid_name(name));
            assert!(save(p, name, &value).is_err());
            assert!(load(p, name).is_err());
        }
        assert!(ensure(Path::new("relative"), Collection::Session).is_err());
        assert!(ensure(&p.join(".."), Collection::Session).is_err());
        let elsewhere = tempfile::tempdir().unwrap();
        symlink(elsewhere.path(), p.join("workdir-link")).unwrap();
        assert!(ensure(&p.join("workdir-link"), Collection::Session).is_err());
        symlink(elsewhere.path(), p.join("ContextPresets")).unwrap();
        assert!(ensure(p, Collection::Session).is_err());
        assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 0);
        fs::remove_file(p.join("ContextPresets")).unwrap();
        ensure(p, Collection::Session).unwrap();
        let victim = tempfile::NamedTempFile::new_in(elsewhere.path()).unwrap();
        fs::write(victim.path(), b"untouched").unwrap();
        symlink(victim.path(), zip(p, "sym.zip")).unwrap();
        fs::hard_link(victim.path(), zip(p, "hard.zip")).unwrap();
        fs::create_dir(zip(p, "dir.zip")).unwrap();
        for name in ["sym", "hard", "dir"] {
            assert!(save(p, name, &value).is_err());
            assert!(load(p, name).is_err());
        }
        assert!(list(p, Collection::Session).unwrap().is_empty());
        assert_eq!(fs::read(victim.path()).unwrap().as_slice(), b"untouched");
    }

    #[test]
    fn oversized_save_preserves_previous_archive() {
        let root = tempfile::tempdir().unwrap();
        let p = root.path();
        let original = json!({"history":["one"]});
        save(p, "keep", &original).unwrap();
        let large = Value::String("x".repeat(MAX_BYTES as usize));
        assert_eq!(save(p, "keep", &large), Err(Error::Invalid));
        assert_eq!(load(p, "keep").unwrap(), original);
        assert_eq!(fs::read_dir(p.join("ContextPresets")).unwrap().count(), 1);
    }

    #[test]
    fn rejects_damaged_oversize_or_noncanonical_archives() {
        let root = tempfile::tempdir().unwrap();
        let p = root.path();
        ensure(p, Collection::Session).unwrap();
        let archive = zip(p, "test.zip");
        // Independently constructed ZIP fixtures: CRC alone is insufficient, and
        // a syntactically valid archive/digest is not enough for a schema match.
        for kind in ["digest", "traversal", "symlink", "extra", "deflate", "version", "json", "trailing"] {
            let out = OpenOptions::new().create(true).truncate(true).write(true).mode(0o600)
                .open(&archive).unwrap();
            assert!(Command::new("/usr/bin/python3").current_dir("/").env_clear()
                .args(["-I", "-S", "-c", r#"
import hashlib, stat, sys, zipfile
kind = sys.argv[1]
data = b'{"version":1,"preset":{}}'
if kind == 'version': data = b'{"version":2,"preset":{}}'
if kind == 'json': data = b'{'
with zipfile.ZipFile(sys.stdout.buffer, 'w') as z:
    entry = zipfile.ZipInfo('../bad' if kind == 'traversal' else 'context-preset.json')
    entry.create_system = 3
    entry.external_attr = ((stat.S_IFLNK if kind == 'symlink' else stat.S_IFREG) | 0o600) << 16
    if kind == 'deflate': entry.compress_type = zipfile.ZIP_DEFLATED
    z.writestr(entry, data)
    if kind == 'extra': z.writestr('extra', b'x')
    z.comment = b'sha256:' + hashlib.sha256(b'x' if kind == 'digest' else data).hexdigest().encode()
if kind == 'trailing': sys.stdout.buffer.write(b'extra')
"#, kind]).stdout(out).status().unwrap().success());
            assert!(load(p, "test").is_err(), "accepted {kind}");
        }
        File::create(archive).unwrap().set_len(MAX_BYTES + 1).unwrap();
        assert_eq!(load(p, "test").unwrap_err(), Error::Invalid);
    }
}
