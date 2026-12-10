"""Private Linux x86_64 Trackr delivery. No network, sudo, key discovery or publication.

This installer itself must arrive by a trusted channel. A manifest signature authenticates
exact bytes/platform, not publisher authority, licensing, source provenance or ABI support.
Packing requires the exact binaries, an independent artifact-specific notice review and a signing key.
"""
import argparse
import contextlib
import fcntl
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shlex
import shutil
import socket
import stat
import subprocess
import sys
import tarfile
import tempfile
import uuid


FORMAT = 'trackr.portable/2'
PRIOR_FORMAT = 'trackr.portable/1'
OWNER = 'trackr.portable.install/1'
PLATFORM = 'linux-x86_64'
PRIOR_BINARIES = ('herdr', 'herdr-trackr', 'herdr-trackr-launch', 'herdr-trackr-tui', 'omp')
BINARIES = (*PRIOR_BINARIES, 'trackr-mcp')
NOTICES = ('LICENSE', 'LICENSE-Herdr', 'LICENSE-OMP', 'NOTICE.md', 'THIRD-PARTY.txt')
MEMBERS = tuple('bin/' + n for n in BINARIES) + tuple('notices/' + n for n in NOTICES)
PRIOR_MEMBERS = tuple(n for n in MEMBERS if n != 'bin/trackr-mcp')
LIMIT = 1024 ** 3
BLOCK = 1024 ** 2
OPENSSL = '/usr/bin/openssl'
SPKI = bytes.fromhex('302a300506032b6570032100')  # canonical RFC 8410 Ed25519 SubjectPublicKeyInfo
SHA = re.compile('[0-9a-f]{64}')
SEMVER = re.compile(r'(?:0|[1-9][0-9]{0,8})(?:\.(?:0|[1-9][0-9]{0,8})){2}')


class Refusal(ValueError):
    pass


def require(ok, reason):
    if not ok:
        raise Refusal(reason)


def encode(value):
    return (json.dumps(value, sort_keys=True, ensure_ascii=True, separators=(',', ':')) + '\n').encode()


def decode(data):
    def unique(pairs):
        obj = dict(pairs)
        require(len(obj) == len(pairs), 'duplicate JSON key')
        return obj
    return json.loads(data, object_pairs_hook=unique)


def version(value):
    require(isinstance(value, str) and SEMVER.fullmatch(value), 'expected version MAJOR.MINOR.PATCH')
    return tuple(map(int, value.split('.')))


def reg(path):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    f = os.fdopen(fd, 'rb')
    if not stat.S_ISREG(os.fstat(fd).st_mode):
        f.close()
        raise Refusal(f'not a regular file: {path}')
    return f


def read_small(path, limit=65536):
    with reg(path) as f:
        b = f.read(limit + 1)
    require(len(b) <= limit, f'oversized file: {path}')
    return b


def digest_file(path):
    with reg(path) as f:
        h = hashlib.sha256()
        while b := f.read(BLOCK):
            h.update(b)
        return h.hexdigest()


def run(argv, *, env=None, check=True):
    return subprocess.run(argv, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          check=check, timeout=120, env=env if env is not None else {'PATH': '/usr/bin:/bin', 'LC_ALL': 'C'})


def key_id(key, public):
    with reg(key):
        der = run([OPENSSL, 'pkey', *(['-pubin'] if public else []), '-in', key,
                   '-pubout', '-outform', 'DER']).stdout
    require(len(der) == len(SPKI) + 32 and der.startswith(SPKI), 'only Ed25519 public keys accepted')
    return hashlib.sha256(der).hexdigest()


def elf(path):
    with reg(path) as f:
        h = f.read(64)
    require(len(h) == 64 and h[:7] == b'\x7fELF\x02\x01\x01' and h[7] in (0, 3)
            and h[16:18] in (b'\x02\0', b'\x03\0') and h[18:20] == b'>\0',
            f'expected Linux x86_64 executable ELF: {path.name}')


def header(name, size):
    entry = tarfile.TarInfo(name)
    entry.size = size
    entry.mode = 0o555 if name.startswith('bin/') else 0o444
    return entry.tobuf(format=tarfile.USTAR_FORMAT)


def manifest_shape(m):
    require(isinstance(m, dict) and set(m) == {'format', 'platform', 'version', 'files'}
            and m['format'] in (FORMAT, PRIOR_FORMAT) and m['platform'] == PLATFORM, 'unsupported manifest or platform')
    version(m['version'])
    files = m['files']
    members = MEMBERS if m['format'] == FORMAT else PRIOR_MEMBERS
    require(isinstance(files, dict) and set(files) == set(members), 'incorrect signed member inventory')
    for name, item in files.items():
        require(isinstance(item, dict) and set(item) == {'bytes', 'sha256'} and type(item['bytes']) is int
                and 0 < item['bytes'] <= (LIMIT if name.startswith('bin/') else LIMIT // 8)
                and isinstance(item['sha256'], str) and SHA.fullmatch(item['sha256']), f'invalid manifest member: {name}')


def stage_input(directory, names, target):
    require(directory.is_dir() and not directory.is_symlink() and {p.name for p in directory.iterdir()} == set(names),
            f'{directory} must contain exactly: {", ".join(names)}')
    target.mkdir()
    for name in names:
        src, dst = directory / name, target / name
        with reg(src) as source, dst.open('xb') as out:
            st = os.fstat(source.fileno())
            require(0 < st.st_size <= (LIMIT if target.name == 'bin' else LIMIT // 8), f'invalid staged size: {src}')
            if target.name == 'bin':
                require(st.st_mode & 0o111, f'not executable: {src}')
            shutil.copyfileobj(source, out, BLOCK)
        if target.name == 'bin':
            elf(dst)
        else:
            require(dst.read_text(encoding='utf-8').strip(), f'empty notice: {name}')


def pack(bin_dir, notice_dir, review, version_string, signing_key, output):
    """Sign a complete private staged inventory; publish output atomically, without clobber."""
    version(version_string)
    signing_key, output = Path(signing_key), Path(output)
    with tempfile.TemporaryDirectory() as tmp:
        stage = Path(tmp)
        stage_input(Path(bin_dir), BINARIES, stage / 'bin')
        stage_input(Path(notice_dir), NOTICES, stage / 'notices')
        source = Path(__file__).resolve().parents[1]
        for name in ('LICENSE', 'NOTICE.md', 'LICENSE-Herdr', 'LICENSE-OMP'):
            original = (source/'native' if name.startswith('LICENSE-') else source)/name
            require(digest_file(stage/'notices'/name) == digest_file(original), f'not the reviewed repository notice: {name}')
        files = {n: {'bytes': (stage/n).stat().st_size, 'sha256': digest_file(stage/n)} for n in MEMBERS}
        require(files['bin/herdr']['sha256'] != files['bin/omp']['sha256'], 'real OMP and Herdr must differ')
        m = dict(format=FORMAT, platform=PLATFORM, version=version_string, files=files)
        manifest_shape(m)
        # A digest comparison binds the staged bytes to the review, not the human's authority.
        # Authenticate the review out of band. Do not ship identities or internal references.
        receipt = decode(read_small(review))
        require(isinstance(receipt, dict) and receipt.get('scope') == 'complete-dependency-notices-for-private-rehearsal'
                and all(isinstance(receipt.get(k), str) and receipt[k].strip() for k in ('reviewer', 'review_reference'))
                and receipt.get('binary_sha256') == {n: files['bin/' + n]['sha256'] for n in BINARIES}
                and receipt.get('notice_sha256') == files['notices/THIRD-PARTY.txt']['sha256'],
                'independent private notice review must match all staged executables and THIRD-PARTY.txt')
        key_id(signing_key, False)
        (stage / 'manifest.json').write_bytes(encode(m))
        run([OPENSSL, 'pkeyutl', '-sign', '-rawin', '-inkey', signing_key, '-in', stage/'manifest.json',
             '-out', stage/'manifest.sig'])
        with tempfile.NamedTemporaryFile(dir=output.parent) as out:
            for name in ('manifest.json', 'manifest.sig', *MEMBERS):
                size = (stage/name).stat().st_size
                out.write(header(name, size))
                with reg(stage/name) as f:
                    shutil.copyfileobj(f, out, BLOCK)
                out.write(bytes(-size % 512))
            out.write(bytes(1024))
            out.flush()
            os.fsync(out.fileno())
            os.link(out.name, output)
            syncdir(output.parent)
        return m


def member(f, name, stage, size=None):
    # This protocol is a deliberately tiny USTAR subset, not a general-purpose extractor.
    # Compare the *entire* header (including raw name/type/size); reject PAX/GNU extensions,
    # hard/symlinks, duplicates, alternate paths, metadata, appended streams and trailing bytes.
    raw = f.read(512)
    require(len(raw) == 512, f'missing member: {name}')
    if size is None:
        size = int(raw[124:135], 8)
        require(0 < size <= 65536, 'bad manifest size')
    require(raw == header(name, size), f'unexpected archive header, order or size: {name}')
    h = hashlib.sha256()
    left = size
    with (stage / name).open('xb') as dest:
        while left:
            chunk = f.read(min(left, BLOCK))
            require(chunk, f'truncated member: {name}')
            h.update(chunk)
            dest.write(chunk)
            left -= len(chunk)
    require(f.read(-size % 512) == bytes(-size % 512), 'invalid tar padding')
    return h.hexdigest()


@contextlib.contextmanager
def verified(bundle, trusted_key):
    """Yield authenticated manifest, private payload snapshot, and external signer fingerprint."""
    trusted_key = Path(trusted_key).absolute()
    with tempfile.TemporaryDirectory(dir='/tmp') as tmp, reg(bundle) as f:
        stage = Path(tmp)
        # Authenticate the same key bytes used for the durable fingerprint across an atomic key-file rotation.
        public = stage/'external-trust.pem'
        public.write_bytes(read_small(trusted_key))
        fingerprint = key_id(public, True)
        member(f, 'manifest.json', stage)
        member(f, 'manifest.sig', stage, 64)
        run([OPENSSL, 'pkeyutl', '-verify', '-rawin', '-pubin', '-inkey', public,
             '-in', stage/'manifest.json', '-sigfile', stage/'manifest.sig'])
        public.unlink()  # never part of the release or a subsequent installation trust source
        manifest = decode(read_small(stage/'manifest.json'))
        manifest_shape(manifest)
        (stage/'bin').mkdir()
        (stage/'notices').mkdir()
        for name in (MEMBERS if manifest['format'] == FORMAT else PRIOR_MEMBERS):
            item = manifest['files'][name]
            require(member(f, name, stage, item['bytes']) == item['sha256'], f'digest mismatch: {name}')
            if name.startswith('bin/'):
                elf(stage/name)
                (stage/name).chmod(0o500)
        require(f.read(1025) == bytes(1024), 'unexpected trailing archive data')
        yield manifest, stage, fingerprint


def canonical(path):
    p = Path(path)
    require(p.is_absolute() and p.resolve(strict=False) == p and not any(ord(c) < 32 for c in str(p)),
            f'expected canonical absolute path without links: {p}')
    return p


def private_dir(path):
    st = path.lstat()
    require(stat.S_ISDIR(st.st_mode) and st.st_uid == os.getuid() and stat.S_IMODE(st.st_mode) == 0o700,
            f'not an owned private directory: {path}')


def safe_parent(path):
    for p in reversed((path, *path.parents)):
        if not p.exists():
            p.mkdir(mode=0o700)
        st = p.lstat()
        require(stat.S_ISDIR(st.st_mode) and st.st_uid in (0, os.getuid())
                and (not st.st_mode & 0o022 or st.st_mode & stat.S_ISVTX),
                f'untrusted install parent: {p}')
    st = path.stat()
    require(st.st_uid == os.getuid() or st.st_mode & stat.S_ISVTX, 'install parent must be user-owned or sticky')


def syncdir(path):
    fd = os.open(path, os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def atomic(path, content, mode=0o600):
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as f:
        temp = Path(f.name)
        try:
            os.fchmod(f.fileno(), mode)
            f.write(content)
            f.flush()
            os.fsync(f.fileno())
            os.replace(temp, path)
            syncdir(path.parent)
        finally:
            temp.unlink(missing_ok=True)


def link_selection(root, target):
    temp = root / ('.select-' + uuid.uuid4().hex)
    temp.symlink_to(target)
    try:
        os.replace(temp, root/'current')
        syncdir(root)
    finally:
        temp.unlink(missing_ok=True)


@contextlib.contextmanager
def directory_lock(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield
    finally:
        os.close(fd)


def private_env(root):
    return {'XDG_CONFIG_HOME': str(root/'data/config'), 'PI_CODING_AGENT_DIR': str(root/'data/agent'),
            'OMP_CODING_AGENT_DIR': str(root/'data/agent'), 'OMP_AGENT_DIR': str(root/'data/agent'),
            'XDG_STATE_HOME': str(root/'data/state'), 'XDG_CACHE_HOME': str(root/'data/cache'),
            'XDG_DATA_HOME': str(root/'data/share')}


def environment(root):
    # Installation validates local files only. Never pass login credentials, private OMP auth
    # selectors, or a session bus to an integration installer or an offline profile check.
    return {'HOME': str(root/'data'), 'PATH': '/usr/bin:/bin', 'LC_ALL': 'C', **private_env(root)}


def entrypoint(root, client):
    # Only these two named entrypoints, inside the install root. No `herdr` or `omp` wrapper.
    # The shared directory lock serializes selector resolution and launcher startup with cutover.
    flags = ('[ "$#" -eq 0 ] || { echo "trackr-herdr takes no arguments" >&2; exit 2; }\nset -- open-herdr'
             if client else '''case "$#:$1:$2" in
  0::|1:--backend-only:|1:check-config:|1:check-source:|3:check-source:--backend-pid|2:extension:enable|2:extension:disable|2:extension:status) ;;
  *) echo 'usage: trackr [--backend-only | check-config | check-source [--backend-pid PID] | extension enable|disable|status]' >&2; exit 2 ;;
esac''')
    q = shlex.quote
    return (f'#!/bin/sh\nset -e\nexec 9<{q(str(root))}\n/usr/bin/flock -sn 9\n'
            f'{flags}\n'
            'unset HERDR_ENV HERDR_CONFIG_PATH HERDR_SOCKET_PATH HERDR_SESSION HERDR_SESSION_NAME HERDR_BIN '
            'HERDR_WORKSPACE_ID HERDR_TAB_ID HERDR_PANE_ID HERDR_CLIENT_SOCKET_PATH TRACKR_OMP_BIN\n'
            + ''.join(f'export {k}={q(v)}\n' for k, v in private_env(root).items())
            + f'p=$(/usr/bin/readlink -e -- {q(str(root/"current"))})\n'
              'exec "$p/bin/herdr-trackr-launch" --config "$p/launch.json" "$@"\n').encode()


AGENT_EXTENSIONS = ('herdr-trackr.ts', 'herdr-omp-agent-state.ts')


def owner_path(root):
    return root/'owner.json'


def save_owner(root, owner):
    atomic(owner_path(root), encode(owner))


def initialize(root, setup, signer):
    # Serialize competing initializers before publishing root. No existing directory, even an
    # empty one, is adopted. Parent lock + private/sticky parent excludes other login writers.
    safe_parent(root.parent)
    with directory_lock(root.parent):
        if os.path.lexists(root):
            return
        with tempfile.TemporaryDirectory(dir=root.parent, prefix='.trackr-init-') as tmp:
            base = Path(tmp)/'new'
            base.mkdir(mode=0o700)
            for name in ('profiles', 'releases', 'data', 'data/agent', 'data/agent/extensions', 'data/config',
                         'data/state', 'data/cache', 'data/share', 'data/saves', 'data/work', 'data/run'):
                (base/name).mkdir(mode=0o700)
            st = base.stat()
            save_owner(base, dict(format=OWNER, root=str(root), uid=st.st_uid, device=st.st_dev,
                                  inode=st.st_ino, signer=signer, setup=setup, versions={}, catalog={}, floor=None,
                                  removing=False, pending=None))
            # Linux RENAME_NOREPLACE: even if a second account creates the name in a sticky parent
            # between inspection and rename, it never loses an (even empty) directory.
            import ctypes
            libc = ctypes.CDLL(None, use_errno=True)
            if libc.renameat2(-100, os.fsencode(base), -100, os.fsencode(root), 1):
                err = ctypes.get_errno()
                raise OSError(err, os.strerror(err), root)
            syncdir(root.parent)


def read_owner(root):
    private_dir(root)
    st = root.stat()
    meta = owner_path(root).lstat()
    require(meta.st_uid == st.st_uid and meta.st_nlink == 1 and stat.S_IMODE(meta.st_mode) == 0o600,
            'missing or unsafe installer owner receipt')
    o = decode(read_small(owner_path(root), 4 * BLOCK))
    require(isinstance(o, dict) and set(o) == {'format', 'root', 'uid', 'device', 'inode', 'signer', 'setup',
            'versions', 'catalog', 'floor', 'removing', 'pending'} and (o['format'], o['root'], o['uid'], o['device'], o['inode']) ==
            (OWNER, str(root), os.getuid(), st.st_dev, st.st_ino) and SHA.fullmatch(o['signer'])
            and isinstance(o['setup'], dict)
            and set(o['setup']) - {'mcp_approvals'} == {'model', 'port', 'session', 'workdir'}
            and type(o['removing']) is bool,
            'not this installation owner/format/path')
    if 'mcp_approvals' in o['setup']:
        selection = o['setup']['mcp_approvals']
        require(isinstance(selection, dict) and set(selection) == {'path', 'from_version'}
                and isinstance(selection['path'], str) and Path(selection['path']).is_absolute(),
                'invalid operator registry selection')
        version(selection['from_version'])
    for v, digest in o['catalog'].items():
        version(v)
        require(isinstance(digest, str) and SHA.fullmatch(digest), 'invalid enrolled release digest')
    for v, item in o['versions'].items():
        version(v)
        require(isinstance(item, dict) and set(item) == {'manifest', 'release', 'profile'}
                and item['manifest'] == o['catalog'].get(v), 'invalid installed version receipt')
    if o['floor'] is not None:
        version(o['floor'])
    for name in ('profiles', 'releases', 'data', 'data/agent', 'data/agent/extensions', 'data/config',
                 'data/state', 'data/cache', 'data/share', 'data/run', 'data/saves'):
        private_dir(root/name)
    return o


def installed_version(root, owner):
    cur = root/'current'
    if not os.path.lexists(cur):
        return None
    target = os.readlink(cur)
    require(target.startswith('profiles/') and target[9:] in owner['versions'], 'unowned current selector')
    return target[9:]


def entries(root, *, mutable=False):
    # Stable receipts include every owned directory, file and mode. Legitimate mutable launch
    # locks and extension enablement have their own strict schema and are not content-pinned.
    result = {}
    def walk(base):
        for p in base.iterdir():
            name = p.relative_to(root).as_posix()
            s = p.lstat()
            require(s.st_uid == os.getuid(), f'not owned: {p}')
            mode = stat.S_IMODE(s.st_mode)
            if stat.S_ISDIR(s.st_mode):
                result[name] = ['dir', mode]
                walk(p)
            else:
                require(stat.S_ISREG(s.st_mode), f'link or special file in owned tree: {p}')
                if mutable and name in ('launch.json.extension.json', 'launch.json.launch.lock'):
                    require(s.st_nlink == 1 and mode == 0o600, f'unsafe launcher state: {p}')
                    if name.endswith('.lock'):
                        require(s.st_size == 0, 'unexpected launcher lock content')
                        continue
                    obj = decode(read_small(p))
                    require(isinstance(obj, dict) and set(obj) == {'enabled'} and type(obj['enabled']) is bool,
                            'invalid extension selection')
                    result[name] = ['state', mode]
                else:
                    result[name] = ['file', mode, digest_file(p)]
    if mutable:
        s = root.lstat()
        require(stat.S_ISDIR(s.st_mode) and s.st_uid == os.getuid() and stat.S_IMODE(s.st_mode) in (0o500, 0o700),
                f'unsafe installation profile: {root}')
    walk(root)
    return result


def check_owned(root, expected, *, profile=False, missing=False):
    if missing and not os.path.lexists(root):
        return
    st = root.lstat()
    require(stat.S_ISDIR(st.st_mode) and st.st_uid == os.getuid()
            and (stat.S_IMODE(st.st_mode) == 0o500 or (profile or missing) and stat.S_IMODE(st.st_mode) == 0o700),
            f'unsafe installation tree: {root}')
    actual = entries(root, mutable=profile)
    require(all(expected.get(k) == value or (missing and value == ['dir', 0o700] and expected.get(k, [None])[0] == 'dir')
                for k, value in actual.items())
            and (missing or actual.keys() == expected.keys()), f'changed or unowned files in {root}; nothing removed')


def session_socket(root, setup, herdr):
    session = setup['session']
    expected = canonical(root/'data/config/herdr/sessions'/session/'herdr.sock')
    r = run([herdr, '--session', session, 'status', 'server', '--json'], env=environment(root), check=False)
    obj = decode(r.stdout)
    require(obj.get('running') is False and obj.get('status') == 'not_running' and obj.get('session') == session,
            'selected Herdr session is running, unhealthy or ambiguous; nothing was replaced')
    sock = canonical(obj['socket'])
    require(sock == expected,
            'pinned Herdr did not resolve the installation-private named session')
    require(len(os.fsencode(sock.with_name('herdr-client.sock'))) <= 107, 'installation path too long for native sockets')
    if sock.parent.exists():
        st = sock.parent.stat()
        require(st.st_uid == os.getuid() and not st.st_mode & 0o022 and not any(sock.parent.iterdir()),
                'retained named Herdr state; refusing to remove or reuse its contents')
    return sock


def owned_lock(path):
    f = reg(path)
    try:
        st = os.fstat(f.fileno())
        require(st.st_uid == os.getuid() and st.st_nlink == 1 and stat.S_IMODE(st.st_mode) == 0o600,
                f'unsafe ownership lock: {path}')
        fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
        return f
    except BaseException:
        f.close()
        raise


def unit_vacancy(profile):
    bus = {k: os.environ[k] for k in ('DBUS_SESSION_BUS_ADDRESS', 'XDG_RUNTIME_DIR', 'HOME') if k in os.environ}
    bus.update(LC_ALL='C', PATH='/usr/bin:/bin')
    # Launcher takes its private .launch.lock before requesting any unit from the manager.
    # An unreachable manager after a launch is *not* evidence of a stopped unit.
    prefix = 'herdr-trackr-' + hashlib.sha256(os.fsencode(profile/'launch.json')).hexdigest()[:16]
    for name in ('backend', 'dashboard', 'herdr', 'private-herdr'):
        unit = f'{prefix}-{name}.service'
        r = run(['/usr/bin/systemctl', '--user', 'show', '--all', '--property=LoadState,ActiveState,MainPID', unit],
                check=False, env=bus)
        values = dict(line.split('=', 1) for line in r.stdout.decode().splitlines() if '=' in line)
        require(set(values) >= {'LoadState', 'ActiveState', 'MainPID'}
                and values['LoadState'] in ('loaded', 'not-found') and values['ActiveState'] == 'inactive'
                and values['MainPID'] == '0', f'cannot prove vacant user unit: {unit}')
        jobs = run(['/usr/bin/systemctl', '--user', '--no-legend', '--no-pager', 'list-jobs', unit], env=bus)
        require(not jobs.stdout.strip(), f'queued user unit job: {unit}')


@contextlib.contextmanager
def vacancy(root, owner):
    with contextlib.ExitStack() as locks:
        # When no launch lock exists yet, prevent a first native launch from creating
        # one between preflight and cutover. Already queued launchers must acquire the
        # existing lock, then reload the original absolute path (retired on switch).
        for v in owner['versions']:
            p = root/'profiles'/v
            if not os.path.lexists(p):  # inactive generations cannot resolve their configured backend
                continue
            lock = p/'launch.json.launch.lock'
            if not os.path.lexists(lock) or stat.S_IMODE(p.stat().st_mode) == 0o500:
                fd = os.open(p, os.O_DIRECTORY | os.O_NOFOLLOW)
                locks.callback(os.close, fd)
                os.fchmod(fd, 0o500)
                locks.callback(os.fchmod, fd, 0o700)
            if os.path.lexists(lock):
                locks.enter_context(owned_lock(lock))
                unit_vacancy(p)
        for name in ('tasks.sqlite3', 'tasks.sqlite3.lock'):
            file = root/'data'/name
            if os.path.lexists(file):
                locks.enter_context(owned_lock(file))
        require(not any((root/'data/run').iterdir()), 'private owner or broker endpoint still present')
        # Reserve the exact address until activation. Never dial, stop, unlink or adopt an occupant.
        listener = locks.enter_context(socket.socket(socket.AF_INET, socket.SOCK_STREAM))
        listener.bind(('127.0.0.1', owner['setup']['port']))
        # An independently surviving OMP does not become safe to remove just because
        # a backend has gone away. Compare only executable inode identities, not command
        # lines or session contents. The named slot, services and DB locks are separate gates.
        identities = set()
        for v in owner['versions']:
            for d in (root/'releases'/v/'bin', profile_location(root, v)/'bin'):
                for name in BINARIES:
                    exe = d/name
                    if exe.is_file():
                        st = exe.stat()
                        identities.add((st.st_dev, st.st_ino))
        if identities:
            for proc in Path('/proc').iterdir():
                if proc.name.isdigit():
                    try:
                        st = (proc/'exe').stat()
                    except (FileNotFoundError, PermissionError, ProcessLookupError):
                        continue
                    require((st.st_dev, st.st_ino) not in identities, 'a packaged application process is still running')
        yield


def data_used(root):
    return (any((root/'data').glob('tasks.sqlite3*')) or any((root/'data/saves').iterdir())
            or any(root.glob('profiles/*/launch.json.launch.lock')))


def release_stage(root, stage, m):
    dest = root/'releases'/m['version']
    expected = {n: ['file', 0o500 if n.startswith('bin/') else 0o400, v['sha256']] for n, v in m['files'].items()}
    expected.update({n: ['file', 0o400, digest_file(stage/n)] for n in ('manifest.json', 'manifest.sig')})
    expected.update({n: ['dir', 0o500] for n in ('bin', 'notices', 'bin/trackr-pane-bin')})
    expected['bin/trackr-pane-bin/omp'] = expected['bin/herdr']
    if not os.path.lexists(dest):
        with tempfile.TemporaryDirectory(dir=dest.parent, prefix='.stage-') as tmp:
            # Seal the tree before activation. Rename within one parent: moving a
            # 0500 directory across parents also requires write access to its '..'.
            tree = Path(tmp)
            shutil.copytree(stage, tree, dirs_exist_ok=True)
            (tree/'bin/trackr-pane-bin').mkdir()
            os.link(tree/'bin/herdr', tree/'bin/trackr-pane-bin/omp')
            for name, spec in expected.items():
                (tree/name).chmod(spec[1])
            tree.chmod(0o500)
            tree.rename(dest)
            syncdir(dest.parent)
    check_owned(dest, expected)
    require((dest/'bin/trackr-pane-bin/omp').samefile(dest/'bin/herdr'), 'incorrect native pane launcher inode')
    return expected


def native_reporter(herdr, destination):
    # Pinned Herdr chooses $HOME/.omp/agent independently of PI_CODING_AGENT_DIR.
    # Never let the native installer discover an existing login or extension slot.
    with tempfile.TemporaryDirectory(dir='/tmp') as tmp:
        home = Path(tmp)
        ext = home/'.omp/agent/extensions'
        ext.mkdir(mode=0o700, parents=True)
        env = {'HOME': str(home), 'PATH': '/usr/bin:/bin', 'LANG': 'C.UTF-8',
               **{f'XDG_{name}_HOME': str(home/name.lower()) for name in ('CONFIG', 'DATA', 'STATE', 'CACHE')}}
        subprocess.run([herdr, 'integration', 'install', 'omp'], cwd=home, env=env, check=True, timeout=30,
                       stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        source = ext/destination.name
        require(list(ext.iterdir()) == [source], 'unexpected native reporter output')
        reporter = read_small(source, BLOCK)
        require(reporter.strip(), 'empty native OMP reporter')
        if os.path.lexists(destination):
            require(read_small(destination, BLOCK) == reporter, 'changed native reporter in pending installation')
        else:
            atomic(destination, reporter, 0o400)


def configure_profile(root, owner, m, current, approvals):
    v = m['version']
    p = root/'profiles'/v
    b = root/'releases'/v/'bin'
    setup = owner['setup']
    sock = session_socket(root, setup, b/'herdr')
    config = p/'launch.json'
    if not p.exists():
        p.mkdir(mode=0o700)
    private_dir(p)
    if (p/'bin').exists():
        (p/'bin').chmod(0o700)  # recover after sealing a staged, not-yet-selected launcher
    cmd = [b/'herdr-trackr-launch', '--config', config, 'install', '--bin-dir', p/'bin',
           '--agent-dir', p/'integration', '--database', root/'data/tasks.sqlite3',
           '--save-directory', root/'data/saves', '--workdir', setup['workdir'], '--listen', f"127.0.0.1:{setup['port']}",
           '--herdr-session', setup['session']]
    run(cmd, env=environment(root))
    native_reporter(b/'herdr', p/'integration/extensions/herdr-omp-agent-state.ts')
    cfg = decode(read_small(config))
    cfg.update(native_editor=dict(herdr=str(b/'herdr'), omp=str(b/'omp'), herdr_socket=str(sock),
                                  owner_socket=str(root/'data/run/owner.sock')),
               native_launch=dict(client='installation', model=setup['model'], broker_socket=str(root/'data/run/broker.sock'),
                                  herdr_sha256=m['files']['bin/herdr']['sha256'], omp_sha256=m['files']['bin/omp']['sha256']))
    if approvals is not None:
        cfg['mcp_approvals'] = approvals
    atomic(config, encode(cfg))
    if current and current != v:
        old_state = root/'profiles'/current/'launch.json.extension.json'
        atomic(p/'launch.json.extension.json', read_small(old_state))
    run([p/'bin/herdr-trackr-launch', '--config', config, 'check-config'], env=environment(root))
    for binary in (p/'bin').iterdir():
        binary.chmod(0o500 if not binary.name.startswith('.') else 0o400)
    (p/'bin').chmod(0o500)
    return entries(p, mutable=True)


def command_slots(root, *, create=False, remove=False, missing=False):
    paths = {root/'trackr': entrypoint(root, False), root/'trackr-herdr': entrypoint(root, True)}
    for path, body in paths.items():
        if os.path.lexists(path):
            st = path.lstat()
            require(stat.S_ISREG(st.st_mode) and st.st_uid == os.getuid() and st.st_nlink == 1
                    and stat.S_IMODE(st.st_mode) == 0o500 and read_small(path) == body, f'changed entrypoint: {path}')
        else:
            require(create or missing, f'missing entrypoint: {path}')
    links = {root/'data/agent/extensions'/n: '../../../current/integration/extensions/' + n for n in AGENT_EXTENSIONS}
    for link, target in links.items():
        if os.path.lexists(link):
            require(link.is_symlink() and os.readlink(link) == target, f'changed private extension slot: {link}')
        else:
            require(create or missing, f'missing private extension slot: {link}')
    if create:
        for path, body in paths.items():
            if not os.path.lexists(path):
                atomic(path, body, 0o500)
        for link, target in links.items():
            if not os.path.lexists(link):
                link.symlink_to(target)
    if remove:
        for path in (*paths, *links):
            path.unlink(missing_ok=True)


def expected_profile_entries(tree, *, complete=False):
    allowed = {'bin', 'integration', 'integration/extensions', 'launch.json', 'launch.json.extension.json',
               'integration/extensions/.herdr-trackr-extension.json', 'integration/extensions/herdr-trackr.ts',
               'integration/extensions/herdr-omp-agent-state.ts',
               'bin/.herdr-trackr-install.json', 'bin/herdr-trackr', 'bin/herdr-trackr-launch', 'bin/herdr-trackr-tui',
               'launch.json.extension-modules'}
    for name in tree:
        require(name in allowed or re.fullmatch(r'launch\.json\.extension-modules/[0-9a-f]{64}'
                r'(?:/(?:questions|todos|screenshots)\.ts)?', name), f'unknown installer output: {name}')
    modules = {p.split('/')[1] for p in tree if p.startswith('launch.json.extension-modules/')}
    require(len(modules) <= 1, 'unreviewed extra extension module generation')
    if complete:
        require(len(modules) == 1, 'missing extension modules')
        prefix = 'launch.json.extension-modules/' + next(iter(modules))
        expected = allowed | {prefix} | {prefix + '/' + n + '.ts' for n in ('questions', 'todos', 'screenshots')}
        require(set(tree) == expected, 'missing native launcher, reporter or extension modules')


def parked_profile(root, v):
    # Same parent so a locked 0500 profile can be retired without reopening its launch gate.
    return root/'profiles'/('.retired-' + v)


def profile_location(root, v):
    live, retired = root/'profiles'/v, parked_profile(root, v)
    require(not (os.path.lexists(live) and os.path.lexists(retired)), f'duplicate profile paths for {v}')
    return retired if os.path.lexists(retired) else live


def retire_others(root, owner, selected):
    for v in owner['versions']:
        path = root/'profiles'/v
        if v != selected and os.path.lexists(path):
            path.rename(parked_profile(root, v))
    syncdir(root/'profiles')


def verify_versions(root, o, missing=False):
    for v, record in o['versions'].items():
        check_owned(root/'releases'/v, record['release'], missing=missing)
        if not missing:
            b = root/'releases'/v/'bin'
            require((b/'herdr').samefile(b/'trackr-pane-bin/omp'), 'changed pane launcher identity')
        check_owned(profile_location(root, v), record['profile'], profile=True, missing=missing)


def runtime_platform():
    require(sys.platform == 'linux' and platform.machine() == 'x86_64', f'requires {PLATFORM}')
    require(os.getuid() != 0 and os.getuid() == os.geteuid(), 'run as the ordinary installation login, never sudo/root')


def install(bundle, trusted_key, root, model=None, port=None, workdir=None, rollback=False, mcp_approvals=None):
    runtime_platform()
    root = canonical(root)
    require(not Path(trusted_key).resolve().is_relative_to(root), 'trust key must be external to the installation')
    if port is not None:
        require(type(port) is int and 0 < port < 65536, 'invalid loopback port')
    if model is not None:
        require(re.fullmatch(r'[^/\s\x00-\x1f]+/[^/\s\x00-\x1f]+', model), 'expected explicit provider/model')
    if workdir is not None:
        workdir = canonical(workdir)
        require(workdir.is_dir(), 'explicit workdir must exist')
    if mcp_approvals is not None:
        path = canonical(mcp_approvals)
        require(not path.is_relative_to(root), 'operator approval registry must be outside the installation')
        require(workdir is None or not path.is_relative_to(workdir), 'operator approval registry must be outside the workdir')
        with reg(path) as f:
            st = os.fstat(f.fileno())
            require(st.st_uid in (0, os.getuid()) and st.st_nlink == 1 and not st.st_mode & 0o222
                    and 0 < st.st_size <= 65536, 'expected a bounded, read-only operator registry')
        mcp_approvals = str(path)
    with verified(bundle, trusted_key) as (m, stage, signer):
        v, mh = m['version'], digest_file(stage/'manifest.json')
        require(mcp_approvals is None or m['format'] == FORMAT, 'prior-format bundles do not support an operator registry')
        if not os.path.lexists(root):
            require(model is not None and port is not None, 'fresh install requires --model and --port')
            require(m['format'] == FORMAT, 'fresh installation requires the current bundle including trackr-mcp')
            longest = root/'data/config/herdr/sessions/t-000000000000/herdr-client.sock'
            require(len(os.fsencode(longest)) <= 107, 'choose a shorter install root for Linux native sockets')
            setup = dict(model=model, port=port, workdir=str(workdir or root/'data/work'), session='t-' + uuid.uuid4().hex[:12])
            if mcp_approvals is not None:
                setup['mcp_approvals'] = {'path': mcp_approvals, 'from_version': v}
            initialize(root, setup, signer)
        private_dir(root)
        with directory_lock(root):
            o = read_owner(root)
            require(not o['removing'], 'finish interrupted uninstall first')
            require(m['format'] == FORMAT or o['catalog'].get(v) == mh or
                    o['pending'] == {'version': v, 'manifest': mh},
                    'a prior-format bundle must already be enrolled by this installation')
            require(o['signer'] == signer, 'signer differs from independent installation trust anchor')
            for k, val in [('model', model), ('port', port), ('workdir', str(workdir) if workdir else None)]:
                require(val is None or val == o['setup'][k], f'installation {k} differs from owner receipt')
            current = installed_version(root, o)
            verify_versions(root, o)
            require(o['catalog'].get(v, mh) == mh, 'a version cannot be repacked or replaced')
            selection = o['setup'].get('mcp_approvals')
            if mcp_approvals is not None:
                require(not Path(mcp_approvals).is_relative_to(o['setup']['workdir']),
                        'operator approval registry must be outside the workdir')
                require(selection is None or selection['path'] == mcp_approvals,
                        'operator registry path differs from enrolled installation; not changing it')
            enroll = mcp_approvals is not None and selection is None
            if enroll:
                require(v not in o['versions'] and not rollback and
                        (not o['catalog'] or current and all(version(v) > version(past) for past in o['catalog'])),
                        'enroll operator registry only on fresh install or upgrade beyond all enrolled versions')
                selection = {'path': mcp_approvals, 'from_version': v}
            # Also retain the pre-enrollment policy if an old generation is reinstalled after
            # uninstall. No approval ever travels backwards with a rollback.
            approvals = (selection['path'] if selection and version(v) >= version(selection['from_version']) else None)
            require(mcp_approvals is None or mcp_approvals == approvals,
                    'operator registry is not enrolled for this generation')
            if mcp_approvals is not None and v in o['versions']:
                cfg = decode(read_small(profile_location(root, v)/'launch.json'))
                require(cfg.get('mcp_approvals') == mcp_approvals,
                        'existing generation has a different operator registry; nothing changed')
            if current == v:
                command_slots(root)
                p = root/'profiles'/v
                require(p.is_dir(), 'current selector has no live profile')
                if stat.S_IMODE(p.stat().st_mode) != 0o700 or any(os.path.lexists(root/'profiles'/other)
                        for other in o['versions'] if other != v):
                    with vacancy(root, o):
                        retire_others(root, o, v)
                return describe(root, v)
            require(not o['floor'] or version(v) >= version(o['floor']), 'rollback prohibited after database or save data')
            require(not current or version(v) >= version(current) or rollback,
                    'selecting an older version before data requires explicit --rollback')
            pending = {'version': v, 'manifest': mh}
            if enroll:
                pending['mcp_approvals'] = mcp_approvals  # Interrupted upgrades must retry that exact selection.
            require(o['pending'] in (None, pending), 'retry the exact previously interrupted signed release first')
            with vacancy(root, o):
                used = data_used(root)
                require(not (used and current) or version(v) >= version(current), 'rollback prohibited after database or save data')
                if current:
                    command_slots(root)
                    session_socket(root, o['setup'], root/'releases'/current/'bin/herdr')
                if v not in o['versions']:
                    if not o['pending']:
                        for dest in (root/'releases'/v, root/'profiles'/v, parked_profile(root, v)):
                            require(not os.path.lexists(dest), f'unowned version destination: {dest}')
                        o['pending'] = pending
                        save_owner(root, o)
                    release = release_stage(root, stage, m)
                    p = root/'profiles'/v
                    fresh_profile = not os.path.lexists(p)
                    if not fresh_profile:
                        expected_profile_entries(entries(p, mutable=True))
                    try:
                        profile = configure_profile(root, o, m, current, approvals if m['format'] == FORMAT else None)
                        expected_profile_entries(profile, complete=True)
                    except (OSError, ValueError, subprocess.SubprocessError):
                        # Never replace the selector or undo user data for a failed preflight.
                        # Reclaim only this attempt's newly-created, unselected output. Leave
                        # preexisting partial/changed state intact for exact signed retry.
                        if fresh_profile:
                            if os.path.lexists(p):
                                expected_profile_entries(entries(p, mutable=True))
                                remove_tree(p)
                            check_owned(root/'releases'/v, release)
                            remove_tree(root/'releases'/v)
                            o['pending'] = None
                            save_owner(root, o)
                        raise
                    o['versions'][v] = dict(manifest=mh, release=release, profile=profile)
                else:
                    session_socket(root, o['setup'], root/'releases'/v/'bin/herdr')
                    live, parked = root/'profiles'/v, parked_profile(root, v)
                    if profile_location(root, v) == live:
                        live.rename(parked)  # retry after journaling but before selecting this version
                    parked.chmod(0o700)
                    if current:
                        atomic(parked/'launch.json.extension.json', read_small(root/'profiles'/current/'launch.json.extension.json'))
                    parked.rename(live)
                    run([live/'bin/herdr-trackr-launch', '--config', live/'launch.json', 'check-config'], env=environment(root))
                command_slots(root, create=True)
                if enroll:
                    o['setup']['mcp_approvals'] = selection
                o['catalog'][v] = mh
                o['pending'] = None
                if used:
                    o['floor'] = max(filter(None, (v, o['floor'])), key=version)
                save_owner(root, o)
                link_selection(root, f'profiles/{v}')
                retire_others(root, o, v)
                return describe(root, v)


def describe(root, v):
    return {'version': v, 'root': str(root), 'launcher': str(root/'trackr'), 'native_client': str(root/'trackr-herdr'),
            'config': str(root/'profiles'/v/'launch.json'), 'database': str(root/'data/tasks.sqlite3')}


def remove_tree(path):
    # Caller checked a closed inventory including hashes (and holds the root lock).
    if not os.path.lexists(path):
        return
    for directory, dirs, files in os.walk(path, topdown=False):
        p = Path(directory)
        p.chmod(0o700)
        for name in files:
            (p/name).unlink()
        for name in dirs:
            (p/name).rmdir()
    path.rmdir()


def uninstall(root):
    runtime_platform()
    root = canonical(root)
    private_dir(root)
    with directory_lock(root):
        o = read_owner(root)
        require(o['pending'] is None, 'complete interrupted signed install before uninstall')
        v = installed_version(root, o)
        verify_versions(root, o, missing=o['removing'])
        if not o['versions'] and not o['removing']:
            require(v is None, 'selector without an owned version')
            return {'retained': str(root/'data')}
        with vacancy(root, o):
            command_slots(root, missing=o['removing'] or not o['versions'])
            if v and not o['removing']:
                session_socket(root, o['setup'], root/'releases'/v/'bin/herdr')
                if data_used(root):
                    o['floor'] = max(filter(None, (v, o['floor'])), key=version)
            o['removing'] = True
            save_owner(root, o)
            (root/'current').unlink(missing_ok=True)
            command_slots(root, remove=True, missing=True)
            for version_string in o['versions']:
                remove_tree(profile_location(root, version_string))
                remove_tree(root/'releases'/version_string)
            o.update(versions={}, removing=False)
            save_owner(root, o)
    return {'retained': str(root/'data'), 'owner_receipt': str(owner_path(root))}


def default_root():
    return Path(os.environ.get('XDG_DATA_HOME') or Path.home()/'.local/share')/'trackr-portable'


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    subs = parser.add_subparsers(required=True, dest='action')
    p = subs.add_parser('pack', help='sign exactly the staged executables and reviewed legal payload')
    p.add_argument('--bin-dir', required=True, type=Path, help=', '.join(BINARIES))
    p.add_argument('--notice-dir', required=True, type=Path, help=', '.join(NOTICES))
    p.add_argument('--version', required=True, metavar='MAJOR.MINOR.PATCH')
    p.add_argument('--review', required=True, type=Path, help='independent private artifact/notice review JSON (not bundled)')
    p.add_argument('--signing-key', required=True, type=Path, help='operator-supplied Ed25519 private PEM (offline)')
    p.add_argument('--output', required=True, type=Path, help='new, uncompressed version-2 USTAR file')
    for name in ('verify', 'install', 'uninstall'):
        p = subs.add_parser(name, help={'verify': 'authenticate every byte without touching an installation',
                                       'install': 'activate a verified private release for this login',
                                       'uninstall': 'remove only unchanged owned software; retain all user data'}[name])
        if name != 'uninstall':
            p.add_argument('bundle', type=Path)
            p.add_argument('--trusted-key', type=Path, required=True, help='Ed25519 PUBLIC KEY PEM from an independent trusted channel')
        if name != 'verify':
            p.add_argument('--root', type=Path, default=default_root(), help='private canonical install root (default: $XDG_DATA_HOME/trackr-portable)')
        if name == 'install':
            p.add_argument('--model', help='explicit provider/model; required on first install')
            p.add_argument('--port', type=int, help='private 127.0.0.1 listener port; required on first install')
            p.add_argument('--workdir', type=Path, help='existing project work directory (default: ROOT/data/work)')
            p.add_argument('--mcp-approvals', type=Path, metavar='FILE',
                           help='explicit external read-only operator registry; enroll at first install or a new forward upgrade')
            p.add_argument('--rollback', action='store_true', help='select an older release BEFORE any database/save data')
    args = parser.parse_args(argv)
    os.umask(0o077)
    try:
        if args.action == 'pack':
            result = pack(args.bin_dir, args.notice_dir, args.review, args.version, args.signing_key, args.output)
        elif args.action == 'verify':
            with verified(args.bundle, args.trusted_key) as (m, _, fingerprint):
                result = {'manifest': m, 'external_key_sha256': fingerprint}
        elif args.action == 'install':
            result = install(args.bundle, args.trusted_key, args.root, args.model, args.port, args.workdir, args.rollback,
                             args.mcp_approvals)
        else:
            result = uninstall(args.root)
        print(json.dumps(result, indent=2))
        return 0
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as e:
        detail = e.stderr.decode(errors='replace').strip() if isinstance(e, subprocess.CalledProcessError) and e.stderr else str(e)
        print('trackr-portable: ' + detail, file=sys.stderr)
        return 1


if __name__ == '__main__':
    raise SystemExit(main())
