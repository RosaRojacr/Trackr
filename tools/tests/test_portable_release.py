"""Portable release qualification; only sign/install in an isolated, networkless non-root namespace.

python3 -m unittest tools.tests.test_portable_release
For full offline lifecycle coverage set TRACKR_PORTABLE_TEST_BIN_DIR (the six actual release
executables), TRACKR_PORTABLE_TEST_NOTICES (reviewed THIRD-PARTY.txt), and
TRACKR_PORTABLE_TEST_REVIEW (independent JSON review of those exact bytes). No shipped fixture
keys, login HOME, user bus, existing sessions or installation roots enter/leave the namespace.
"""
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tarfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
CLI = ROOT/'tools/portable_release.py'
INSIDE = __name__ == '__main__' and sys.argv[1:] == ['--inside']
BINS = ('herdr', 'herdr-trackr', 'herdr-trackr-launch', 'herdr-trackr-tui', 'omp', 'trackr-mcp')
NOTICES = ('LICENSE', 'LICENSE-Herdr', 'LICENSE-OMP', 'NOTICE.md', 'THIRD-PARTY.txt')


@unittest.skipIf(INSIDE, 'outer namespace runner')
class PortableNamespace(unittest.TestCase):
    def test_private_release(self):
        uid = os.getuid()
        self.assertNotEqual(uid, 0, 'run as non-root with bwrap and unprivileged user namespaces')
        cmd = ['bwrap', '--unshare-all', '--new-session', '--die-with-parent', '--clearenv',
               '--ro-bind', '/usr', '/usr', '--symlink', 'usr/bin', '/bin', '--symlink', 'usr/lib', '/lib',
               '--symlink', 'usr/lib64', '/lib64', '--proc', '/proc', '--dev', '/dev', '--tmpfs', '/tmp',
               '--setenv', 'HOME', '/tmp/home', '--setenv', 'PATH', '/usr/bin', '--setenv', 'LANG', 'C.UTF-8',
               '--chdir', '/tmp']
        for ns in ('user', 'pid', 'mnt', 'net'):
            cmd += ['--setenv', 'OUTER_' + ns, str(Path('/proc/self/ns', ns).stat().st_ino)]
        for rel in ('tools/portable_release.py', 'tools/tests/test_portable_release.py', 'LICENSE', 'NOTICE.md',
                    'native/LICENSE-Herdr', 'native/LICENSE-OMP', 'vendor/winapi/LICENSE-APACHE'):
            cmd += ['--ro-bind', str(ROOT/rel), '/src/' + rel]
        actual, notices = os.getenv('TRACKR_PORTABLE_TEST_BIN_DIR'), os.getenv('TRACKR_PORTABLE_TEST_NOTICES')
        review = os.getenv('TRACKR_PORTABLE_TEST_REVIEW')
        self.assertEqual(len({bool(actual), bool(notices), bool(review)}), 1,
                         'supply all three exact candidate inputs or none')
        if actual:
            for name in BINS:
                cmd += ['--ro-bind', str(Path(actual).resolve()/name), '/actual/' + name]
            cmd += ['--ro-bind', str(Path(notices).resolve()), '/reviewed-notices.txt']
            cmd += ['--ro-bind', str(Path(review).resolve()), '/review.json']
        result = subprocess.run([*cmd, '--', '/usr/bin/python3', '-B', '/src/tools/tests/test_portable_release.py', '--inside'],
                                text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        self.assertEqual(result.returncode, 0, result.stdout)
        sys.stderr.write(result.stdout)


@unittest.skipUnless(INSIDE, 'executed only inside disposable namespace')
class ReleaseProtocol(unittest.TestCase):
    def cli(self, *args, good=True):
        p = subprocess.run([sys.executable, '-B', CLI, *args], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        if good:
            self.assertEqual(p.returncode, 0, p.stderr.decode())
            return json.loads(p.stdout)
        self.assertNotEqual(p.returncode, 0, p.stdout.decode())

    @classmethod
    def setUpClass(cls):
        os.umask(0o077)
        if (os.getuid() == 0 or Path.cwd() != Path('/tmp') or any(
                ns not in os.environ or os.environ[ns] == str(Path('/proc/self/ns', ns[6:]).stat().st_ino)
                for ns in ('OUTER_user', 'OUTER_pid', 'OUTER_mnt', 'OUTER_net'))):
            raise RuntimeError('fixture signing requires the external bwrap runner and isolated non-root namespaces')
        Path('/tmp/home').mkdir()
        for name in ('publisher', 'untrusted'):
            subprocess.run(['openssl', 'genpkey', '-algorithm', 'ED25519', '-out', name], check=True)
            subprocess.run(['openssl', 'pkey', '-in', name, '-pubout', '-out', name + '.pub'], check=True)
        cls.bin = Path('/tmp/bin'); cls.bin.mkdir()
        for name in BINS:
            shutil.copy2('/usr/bin/openssl' if name == 'omp' else '/usr/bin/true', cls.bin/name)
        cls.notices = Path('/tmp/notices'); cls.notices.mkdir()
        for name in NOTICES:
            source = (ROOT/'native' if name.startswith('LICENSE-') else ROOT)/name
            if name == 'THIRD-PARTY.txt':
                # Real notice text for a format-only corpus, NOT a rights/fitness assertion about the fixture ELFs.
                source = ROOT/'vendor/winapi/LICENSE-APACHE'
            shutil.copy2(source, cls.notices/name)
        # Synthetic format-only corpus. Never derive a receipt for the real lifecycle inputs.
        Path('format-review.json').write_text(json.dumps({
            'scope': 'complete-dependency-notices-for-private-rehearsal',
            'reviewer': 'format-only test', 'review_reference': 'not a release review',
            'binary_sha256': {n: hashlib.sha256((cls.bin/n).read_bytes()).hexdigest() for n in BINS},
            'notice_sha256': hashlib.sha256((cls.notices/'THIRD-PARTY.txt').read_bytes()).hexdigest(),
        }))

    def pack(self, out, version='1.2.3', binaries=None, good=True):
        return self.cli('pack', '--bin-dir', binaries or self.bin, '--notice-dir', self.notices, '--signing-key', 'publisher',
                        '--review', '/review.json' if binaries else 'format-review.json',
                        '--version', version, '--output', out, good=good)

    def test_closed_staging(self):
        extra = self.bin/'unexpected'; extra.touch()
        try:
            self.pack('extra.tar', good=False)
        finally:
            extra.unlink()
        f = self.notices/'LICENSE-OMP'; f.rename('saved-notice')
        try:
            self.pack('missing.tar', good=False)
            f.symlink_to('/tmp/saved-notice')
            self.pack('linked-source.tar', good=False)
            f.unlink(); f.write_text('substitute')
            self.pack('substituted.tar', good=False)
        finally:
            f.unlink(missing_ok=True); Path('saved-notice').rename(f)
        connector = self.bin/'trackr-mcp'
        connector.rename('saved-connector')
        try:
            self.pack('missing-connector.tar', good=False)
            shutil.copy2('/usr/bin/openssl', connector)
            self.pack('unreviewed-connector.tar', good=False)
        finally:
            connector.unlink(missing_ok=True); Path('saved-connector').rename(connector)
        for n in ('extra', 'missing', 'linked-source', 'substituted', 'missing-connector', 'unreviewed-connector'):
            self.assertFalse(Path(n+'.tar').exists())

    def test_independent_verifier_and_invalid_archives(self):
        bundle = Path('/tmp/signed.tar'); m = self.pack(bundle)
        self.pack(bundle, good=False)  # no overwrite
        checked = self.cli('verify', bundle, '--trusted-key', 'publisher.pub')
        self.assertEqual(checked['manifest'], m)
        with tarfile.open(bundle, 'r:') as tf:
            members = tf.getmembers()
            self.assertEqual({p.name for p in members}, {'manifest.json', 'manifest.sig', *(f'bin/{n}' for n in BINS),
                                                         *(f'notices/{n}' for n in NOTICES)})
            for n in ('manifest.json', 'manifest.sig'):
                Path(n).write_bytes(tf.extractfile(n).read())
            manifest = json.loads(Path('manifest.json').read_bytes())
            self.assertEqual(manifest['platform'], 'linux-x86_64')
            self.assertEqual(manifest['format'], 'trackr.portable/2')
            for n, spec in manifest['files'].items():
                data = tf.extractfile(n).read()
                self.assertEqual((len(data), hashlib.sha256(data).hexdigest()), (spec['bytes'], spec['sha256']))
            first = tf.getmember('bin/herdr'); sig = tf.getmember('manifest.sig')
        subprocess.run(['openssl', 'pkeyutl', '-verify', '-rawin', '-pubin', '-inkey', 'publisher.pub',
                        '-in', 'manifest.json', '-sigfile', 'manifest.sig'], check=True)
        data = bundle.read_bytes(); bad = Path('invalid.tar'); root = Path('/tmp/not-created')
        def refused(blob, key='publisher.pub'):
            bad.write_bytes(blob)
            self.cli('install', bad, '--trusted-key', key, '--root', root, '--port', '18126', '--model', 'local/test', good=False)
            self.assertFalse(root.exists())
        refused(data, 'untrusted.pub')
        for off in (first.offset_data, sig.offset_data):
            refused(data[:off] + bytes([data[off] ^ 1]) + data[off+1:])
        for path, kind in [('../outside', tarfile.REGTYPE), ('/absolute', tarfile.REGTYPE),
                           ('manifest.json', tarfile.REGTYPE), ('bin/herdr', tarfile.SYMTYPE), ('bin/herdr', tarfile.LNKTYPE)]:
            entry = tarfile.TarInfo(path); entry.size, entry.mode, entry.type = first.size, first.mode, kind
            refused(data[:first.offset] + entry.tobuf(format=tarfile.USTAR_FORMAT) + data[first.offset+512:])
        refused(data[:-512]); refused(data + data)
        def regular(name, body):
            entry = tarfile.TarInfo(name)
            entry.mode, entry.size = 0o444, len(body)
            return entry.tobuf(format=tarfile.USTAR_FORMAT) + body + bytes(-len(body) % 512)
        def signed_manifest(value):
            body = json.dumps(value).encode()
            Path('alternate.json').write_bytes(body)
            sig = subprocess.check_output(['openssl', 'pkeyutl', '-sign', '-rawin', '-inkey', 'publisher',
                                           '-in', 'alternate.json'])
            return regular('manifest.json', body) + regular('manifest.sig', sig)
        for alternate in ({**manifest, 'platform': 'linux-aarch64'}, {**manifest, 'version': '../1.2'},
                          {**manifest, 'format': 'trackr.portable/1'},
                          *({**manifest, 'files': {k: v for k, v in manifest['files'].items() if k != omit}}
                            for omit in ('notices/LICENSE-OMP', 'bin/trackr-mcp'))):
            refused(signed_manifest(alternate) + data[first.offset:])
        # Old manifests have their own closed inventory. They remain verifiable, but the
        # current installer must not create a fresh generation lacking the signed connector.
        old = {**m, 'format': 'trackr.portable/1',
               'files': {k: v for k, v in m['files'].items() if k != 'bin/trackr-mcp'}}
        connector = next(p for p in members if p.name == 'bin/trackr-mcp')
        end = connector.offset_data + connector.size + (-connector.size % 512)
        old_bundle = signed_manifest(old) + data[first.offset:connector.offset] + data[end:]
        bad.write_bytes(old_bundle)
        self.assertEqual(self.cli('verify', bad, '--trusted-key', 'publisher.pub')['manifest'], old)
        refused(old_bundle)

    @unittest.skipUnless(Path('/actual').is_dir(), 'supply the six reviewed release ELFs, notice payload and review')
    def test_real_offline_lifecycle(self):
        import fcntl
        import sqlite3
        (self.notices/'THIRD-PARTY.txt').unlink()
        shutil.copyfile('/reviewed-notices.txt', self.notices/'THIRD-PARTY.txt')
        for v in ('1.0.0', '1.1.0'):
            self.pack(v+'.tar', version=v, binaries=Path('/actual'))
        seen = {}
        def preserve(path, body):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(body)
            seen[path] = body
        def assert_preserved():
            for path, body in seen.items():
                self.assertEqual(path.read_bytes(), body, path)
        root = Path('/tmp/t'); original = Path.home()/'.omp'/'agent'; original.mkdir(parents=True)
        (original/'sentinel').write_bytes(b'leave alone')
        preserve(original/'sessions/work/existing.jsonl', b'unchanged login history\n')
        preserve(original/'mcp.json', b'{"mcpServers":{}}\n')
        def install(v, *opts, good=True):
            return self.cli('install', v+'.tar', '--trusted-key', 'publisher.pub', '--root', root, *opts, good=good)
        first = install('1.0.0', '--port', '18126', '--model', 'local/test')
        self.assertEqual(install('1.0.0'), first)
        def launcher(*opts):
            subprocess.run([root/'trackr', *opts], check=True)
        launcher('check-config'); launcher('extension', 'disable')
        cfg = json.loads(Path(first['config']).read_bytes())
        self.assertIsNone(cfg.get('mcp_approvals'))
        # This test selects only a pathname; neither file grants a real workspace/provider.
        registry, other = Path('/tmp/registry.json'), Path('/tmp/other.json')
        for path in (registry, other):
            preserve(path, b'{}\n'); path.chmod(0o400)
        install('1.0.0', '--mcp-approvals', registry, good=False)
        binary = Path(cfg['native_editor']['herdr']).with_name('trackr-mcp')
        self.assertEqual(hashlib.sha256(binary.read_bytes()).digest(), hashlib.sha256(Path('/actual/trackr-mcp').read_bytes()).digest())
        cli = subprocess.run([binary, 'connect', '--help'], capture_output=True, check=True, timeout=10)
        self.assertIn(b'connect', cli.stdout)
        self.assertNotEqual(subprocess.run([binary, 'connect', 'alma'], capture_output=True, timeout=10).returncode, 0,
                            'no provider approval or managed session exists')
        preserve(root/'data/agent/sessions/work/private.jsonl', b'unchanged private history\n')
        preserve(root/'data/agent/mcp.json', b'{"mcpServers":{}}\n')
        self.assertEqual(cfg['native_launch']['client'], 'installation')
        self.assertEqual(cfg['database'], str(root/'data/tasks.sqlite3'))
        for extension in ('herdr-trackr.ts', 'herdr-omp-agent-state.ts'):
            source = (root/'data/agent/extensions'/extension).resolve(strict=True)
            self.assertTrue(source.is_relative_to(Path(first['config']).parent/'integration/extensions'))
            self.assertGreater(source.stat().st_size, 0)
        self.assertTrue(os.path.samefile(cfg['native_editor']['herdr'], Path(cfg['native_editor']['herdr']).with_name('trackr-pane-bin')/'omp'))
        for name in ('herdr', 'omp'):
            h = hashlib.sha256()
            with open(cfg['native_editor'][name], 'rb') as f:
                for chunk in iter(lambda: f.read(1024*1024), b''):
                    h.update(chunk)
            self.assertEqual(cfg['native_launch'][name+'_sha256'], h.hexdigest())
        current = os.readlink(root/'current')
        with socket.socket() as listener:
            listener.bind(('127.0.0.1', 18126)); install('1.1.0', '--mcp-approvals', registry, good=False)
        self.assertEqual(os.readlink(root/'current'), current)
        with socket.socket(socket.AF_UNIX) as broker:
            broker.bind(cfg['native_launch']['broker_socket']); install('1.1.0', good=False)
        Path(cfg['native_launch']['broker_socket']).unlink()
        install('1.1.0', '--mcp-approvals', registry); launcher('check-config')
        def selected():
            return json.loads((root/'current/launch.json').read_bytes()).get('mcp_approvals')
        self.assertEqual(selected(), str(registry))
        install('1.1.0', '--mcp-approvals', other, good=False)
        install('1.0.0', '--rollback', '--mcp-approvals', registry, good=False)
        self.assertEqual(selected(), str(registry))
        self.assertFalse(Path(first['config']).exists(), 'retired configs must not start a stale backend')
        self.assertIs(json.loads((root/'current/launch.json.extension.json').read_bytes())['enabled'], False)
        install('1.0.0', good=False); install('1.0.0', '--rollback'); assert_preserved()
        self.assertIsNone(selected())
        db = Path(first['database'])
        connection = sqlite3.connect(db)
        try:
            connection.execute('CREATE TABLE retained (note TEXT)')
            connection.execute("INSERT INTO retained VALUES ('user data')")
            connection.commit()
        finally:
            connection.close()
        original_data = db.read_bytes()
        preserve(root/'data/saves/workspace.json', b'{"keep":true}\n')
        install('1.1.0'); assert_preserved()
        self.assertEqual(selected(), str(registry))
        self.assertEqual(db.read_bytes(), original_data)
        install('1.0.0', '--rollback', good=False)
        def remove(good=True):
            self.cli('uninstall', '--root', root, good=good)
        with db.open('rb') as f:
            fcntl.flock(f, fcntl.LOCK_EX); remove(False)
        foreign = root/'current/unowned'; foreign.write_bytes(b'mine')
        remove(False); self.assertEqual(foreign.read_bytes(), b'mine'); foreign.unlink()
        remove(); remove()
        self.assertFalse(os.path.lexists(root/'current')); self.assertFalse((root/'trackr-herdr').exists())
        self.assertEqual(db.read_bytes(), original_data)
        self.assertEqual({p.name for p in original.iterdir()}, {'mcp.json', 'sessions', 'sentinel'})
        self.assertEqual((original/'sentinel').read_bytes(), b'leave alone'); assert_preserved()
        install('1.0.0', '--rollback', good=False); install('1.1.0')
        self.assertEqual(selected(), str(registry)); remove()
        fresh = self.cli('install', '1.1.0.tar', '--trusted-key', 'publisher.pub', '--root', '/tmp/t2',
                         '--port', '18127', '--model', 'local/test', '--mcp-approvals', registry)
        self.assertEqual(json.loads(Path(fresh['config']).read_bytes())['mcp_approvals'], str(registry))
        self.cli('uninstall', '--root', '/tmp/t2'); assert_preserved()


def load_tests(loader, _tests, _pattern):
    return loader.loadTestsFromTestCase(ReleaseProtocol if INSIDE else PortableNamespace)


if __name__ == '__main__':
    unittest.main(argv=[sys.argv[0]], verbosity=2)
