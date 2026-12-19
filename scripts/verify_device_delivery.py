"""Exercise Windows suite installation and isolate device recall across disposable homes."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


def require(ok, message):
    if not ok:
        raise RuntimeError(message)


def digest(file):
    return hashlib.sha256(file.read_bytes()).hexdigest()


def require_preserved(files, phase):
    for path, expected in files.items():
        actual = path.read_bytes() if path.exists() else None
        require(actual == expected, f'{phase}: {path.name} changed in {path.parents[1].name}')


def stage(root, suite, dist):
    scripts = root / 'assets' / 'scripts'
    scripts.mkdir(parents=True)
    package = scripts.parent / 'dist' / 'agent-memory'
    package.mkdir(parents=True)
    (root / 'agent-memory').mkdir()
    shutil.copyfile(suite / 'INSTALL.md', root / 'INSTALL.md')
    for name in ('61-install-agent-memory.ps1', 'agent-memory-common.ps1', 'recall_embedding.py'):
        shutil.copyfile(suite / 'assets' / 'scripts' / name, scripts / name)
    for name in ('agent-memory.exe', 'build-manifest.json', 'NOTICE', 'LICENSE'):
        shutil.copyfile(dist / name, package / name)
    for name in ('NOTICE', 'LICENSE'):
        shutil.copyfile(suite / 'agent-memory' / name, root / 'agent-memory' / name)


class Receiver:
    def __init__(self, home, marker):
        self.home = home
        self.marker = marker
        self.notes = home / '.memory'
        self.notes.mkdir(parents=True)
        self.program = home / '.agent-memory'
        self.exe = self.program / 'bin' / 'agent-memory.exe'
        self.config = self.program / 'recall.json'
        self.env = {k: os.environ[k] for k in
                    ('SystemRoot', 'WINDIR', 'PATH', 'PATHEXT', 'COMSPEC') if k in os.environ}
        for key in ('HOME', 'USERPROFILE', 'TEMP', 'TMP', 'APPDATA', 'LOCALAPPDATA'):
            self.env[key] = str(home)
        self.note = self.notes / '2026-01-10_decision.md'
        self.write_note('active')

    def write_note(self, status):
        self.note.write_text(
            f'---\nsummary: Routing decision\nstatus: {status}\nverified_at: 2026-01-10\n'
            f'---\nRouteEvidence {self.marker}\n', encoding='utf-8')

    def run(self, args, payload=b'', *, check=True):
        return subprocess.run(args, input=payload, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                              cwd=self.home, env=self.env, check=check, timeout=90)

    def install(self, root, replace=False):
        dist = root / 'assets/dist/agent-memory'
        helper_source = 'assets/scripts/recall_embedding.py'
        manifest_source = dist / 'build-manifest.json'
        manifest_hash = digest(manifest_source)
        binary_hash = digest(dist / 'agent-memory.exe')
        helper_hash = digest(root / helper_source)
        manifest = json.loads(manifest_source.read_text(encoding='utf-8-sig'))
        program_root = '<user-home>/.agent-memory/bin'
        runtime_root = '<user-home>/.session-evidence'
        require(manifest['runtime']['programRoot'] == program_root
                and manifest['runtime']['runtimeRoot'] == runtime_root,
                'Distribution manifest has nonportable install paths')
        require(manifest['binarySha256'].lower() == binary_hash,
                'Staged binary does not match the distribution manifest')
        shell = Path(self.env['SystemRoot']) / 'System32/WindowsPowerShell/v1.0/powershell.exe'
        cmd = [shell, '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File',
               root / 'assets/scripts/61-install-agent-memory.ps1',
               '-SuiteRoot', root, '-UserRoot', self.home]
        if replace:
            # Only for this test's private same-version build and rollback.
            cmd.append('-AllowDowngrade')
        r = self.run(cmd, check=False)
        require(r.returncode == 0,
                f'Installer exited {r.returncode}: {r.stderr.decode("utf-8", "replace")[-1200:]}')
        require(digest(self.exe) == binary_hash,
                'Installed binary does not match the staged package')
        require(digest(self.program / 'build-manifest.json') == manifest_hash,
                'Installed manifest does not match the staged package')
        require(digest(self.program / 'scripts/recall_embedding.py') == helper_hash,
                'Installed helper does not match the staged suite')
        record = json.loads((self.program / 'install.json').read_text(encoding='utf-8-sig'))
        expected = {
            'component': manifest['component'],
            'version': manifest['version'],
            'target': manifest['target'],
            'builtAtUtc': manifest['build']['builtAtUtc'],
            'binarySha256': manifest['binarySha256'],
            'manifestSha256': manifest_hash,
            'manifestPath': 'build-manifest.json',
            'source': 'assets/dist/agent-memory/build-manifest.json',
            'runtimeRoot': runtime_root,
            'helperScript': {
                'path': '<user-home>/.agent-memory/scripts/recall_embedding.py',
                'sha256': helper_hash,
                'source': helper_source,
            },
        }
        for key, value in expected.items():
            require(record.get(key) == value, f'Install record mismatch: {key}')
        return binary_hash

    def configure(self):
        config = dict(version=2, sources=[dict(source_id='device', kind='device',
                      root=str(self.notes), enabled=True)], source_order=['device'],
                      cache_root=str(self.home / 'cache'), domain='default',
                      interpreter={'kb': {'command': sys.executable}}, telemetry={'enabled': False})
        self.config.write_text(json.dumps(config), encoding='utf-8')

    def cli(self, name, *, expect_error=False, **args):
        result = self.run([self.exe, name, '--config', self.config],
                          json.dumps(args).encode() if args else b'', check=False)
        require(result.returncode == (5 if expect_error else 0),
                f'{name}: unexpected CLI exit {result.returncode}')
        return json.loads(result.stdout)

    def mcp(self, name, *, expect_error=False, **args):
        messages = [
            dict(id=1, method='initialize', params={'protocolVersion': '2024-11-05'}),
            dict(method='notifications/initialized', params={}),
            dict(id=2, method='tools/call', params={'name': name, 'arguments': args}),
        ]
        data = ''.join(json.dumps(dict(jsonrpc='2.0', **msg)) + '\n' for msg in messages)
        r = self.run([self.exe, 'mcp', '--config', self.config], data.encode())
        init, answer = map(json.loads, r.stdout.splitlines())
        require(init['id'] == 1 and answer['id'] == 2, 'Invalid MCP handshake or response')
        result = answer['result']
        require(result['isError'] is expect_error, f'{name}: unexpected MCP error flag')
        require(json.loads(result['content'][0]['text']) == result['structuredContent'],
                'MCP text differs from structured response')
        return result['structuredContent']

    def rejected(self, ref, code):
        for call in (self.cli, self.mcp):
            result = call('memory_read', ref=ref, expect_error=True)
            require(result['ok'] is False and result['code'] == code
                    and not result.get('text') and not result.get('segments'),
                    f'{call.__name__}: expected {code} without evidence')

    def read_evidence(self, ref, note=None):
        note = self.note if note is None else note
        span = ref['text_range']
        expected = note.read_bytes()[span['byte_start']:span['byte_end']]
        for call in (self.cli, self.mcp):
            read = call('memory_read', ref=ref)
            require(read['ok'] and read['text'].encode() == expected and self.marker in read['text'],
                    f'{call.__name__}: ref is not local, byte-exact evidence')
        return expected

    def search_hit(self, mode, query):
        def search(call):
            hits = call('memory_search', query=query, mode=mode)['results']
            require(len(hits) == 1, f'{mode}/{query}: expected one device hit')
            return hits[0]
        hit = search(self.cli)
        peer = search(self.mcp)
        require(hit['ref'] == peer['ref'] and hit['title'] == peer['title']
                and hit.get('related', []) == peer.get('related', []),
                f'{mode}/{query}: CLI and MCP disagree')
        return hit

    def probe(self, mode, warning=None, *, stale=False):
        hit = self.search_hit(mode, 'RouteEvidence')
        prefix = '[索引已过期]' if stale else ''
        expected = prefix + (f'[{warning}] ' if warning else '') + 'Routing decision'
        require(hit['title'] == expected, f'{mode}: expected {expected}, got {hit["title"]}')
        if stale:
            self.rejected(hit['ref'], 'REF_STALE')
        else:
            self.read_evidence(hit['ref'])
        return hit['ref']


def verify_replacements(root, package):
    query = 'SuccessorEvidence'
    modes = ('legacy', 'exact', 'auto', 'hybrid')
    a = Receiver(root / '替代设备 A', 'A-local')
    b = Receiver(root / '替代设备 B', 'B-local')
    targets = {receiver: receiver.notes / '2026-01-11_new_decision.md' for receiver in (a, b)}
    protected = {}
    for receiver, successor in targets.items():
        receiver.note.write_text(
            '---\nsummary: Old decision\nstatus: superseded\nverified_at: 2026-01-10\n'
            f'superseded_by: {successor.stem}\n---\n{query} {receiver.marker}\n', encoding='utf-8')
        successor.write_text(
            '---\nsummary: New decision\nstatus: deprecated\nverified_at: 2026-01-11\n'
            f'---\nSuperseding decision on {receiver.marker} 设备.\n', encoding='utf-8')
        protected[receiver.note] = receiver.note.read_bytes()
        protected[successor] = successor.read_bytes()
        protected[receiver.config] = None
    for receiver in targets:
        receiver.install(package)
        require_preserved(protected, 'Replacement fixture install')
        receiver.configure()
        protected[receiver.config] = receiver.config.read_bytes()
        receiver.cli('index')

    refs = {receiver: [] for receiver in targets}
    for mode in modes:
        for receiver, successor in targets.items():
            hit = receiver.search_hit(mode, query)
            require(hit['title'] == '[已替代] Old decision'
                    and hit['ref']['rel_path'] == receiver.note.name,
                    f'{mode}: expected the original superseded decision')
            related = hit.get('related', [])
            require(len(related) == 1, f'{mode}: expected one replacement for {receiver.marker}')
            require(related[0]['title'] == '[替代指向] [已弃用] New decision',
                    f'{mode}: unexpected replacement title for {receiver.marker}')
            ref = related[0]['ref']
            require(ref['rel_path'] == successor.name
                    and ref['root_sha256'] == hit['ref']['root_sha256'],
                    f'{mode}: replacement ref must resolve to the local successor')
            require(receiver.read_evidence(ref, successor) == protected[successor],
                    f'{mode}: replacement ref must cover the original successor bytes')
            refs[receiver].append(ref)
        for receiver, peer in ((a, b), (b, a)):
            receiver.rejected(refs[peer][-1], 'REF_ROOT_MISMATCH')
    require_preserved(protected, 'Before editing successor fixtures')

    for receiver, successor in targets.items():
        original = protected[successor]
        edited = original.replace('设备'.encode(), '决策'.encode())
        require(edited != original and len(edited) == len(original), 'Expected a same-size edit')
        successor.write_bytes(edited)
        for ref in refs[receiver]:
            receiver.rejected(ref, 'REF_STALE')
        renamed = successor.with_name('2026-01-11_different_decision.md')
        successor.rename(renamed)
        protected[successor] = None
        protected[renamed] = edited
        for mode in modes:
            require(not receiver.search_hit(mode, query).get('related'),
                    f'{mode}: reported a missing successor for {receiver.marker}')
    require_preserved(protected, 'After replacement checks')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--suite', type=Path, required=True)
    parser.add_argument('--dist', type=Path, required=True)
    parser.add_argument('--previous', type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='am-delivery-') as tmp:
        root = Path(tmp)
        package = root / 'suite'
        stage(package, args.suite, args.dist)
        a = Receiver(root / '设备 A', 'A-local')
        b = Receiver(root / '设备 B', 'B-local')
        protected = {path: content for r in (a, b) for path, content in (
            (r.note, r.note.read_bytes()), (r.config, None))}
        if args.previous:
            previous = root / 'previous'
            stage(previous, args.suite, args.previous)
            old_binary = a.install(previous)
            require_preserved(protected, 'Previous install')
            a.configure()
            protected[a.config] = a.config.read_bytes()
            a.cli('index')
            old_ref = a.probe('exact')
            require_preserved(protected, 'Previous release recall')
        a.write_note('superseded')
        protected[a.note] = a.note.read_bytes()
        new_binary = a.install(package, replace=bool(args.previous))
        require_preserved(protected, 'Candidate install on A')
        if not args.previous:
            a.configure()
            protected[a.config] = a.config.read_bytes()
        b.install(package)
        require_preserved(protected, 'Candidate install on B')
        b.configure()
        protected[b.config] = b.config.read_bytes()
        a.probe('legacy', '已替代')
        if args.previous:
            require(new_binary != old_binary, 'Upgrade and rollback require distinct binaries')
            a.rejected(old_ref, 'REF_STALE')
            for mode in ('exact', 'auto', 'hybrid'):
                require(a.probe(mode, '已替代', stale=True) == old_ref,
                        f'{mode}: unexpected cached ref')
        for receiver in (a, b):
            receiver.cli('index')
        for mode in ('exact', 'auto', 'hybrid'):
            ref = a.probe(mode, '已替代')
            other = b.probe(mode)
            b.rejected(ref, 'REF_ROOT_MISMATCH')
            a.rejected(other, 'REF_ROOT_MISMATCH')
        if args.previous:
            evidence = a.read_evidence(ref)
            require_preserved(protected, 'Before rollback')
            require(a.install(previous, replace=True) == old_binary,
                    'Rollback did not restore the originally installed binary')
            require_preserved(protected, 'After rollback')
            restored = a.search_hit('exact', 'RouteEvidence')
            require(restored['ref'] == ref, 'Rollback search lost the indexed evidence')
            require(a.read_evidence(ref) == evidence, 'Rollback changed the referenced bytes')
        require_preserved(protected, 'After recall checks')
        verify_replacements(root, package)
        print(json.dumps(dict(ok=True, devices=2, transports=['cli', 'mcp'],
                              replacement_devices=2,
                              upgrade_and_rollback=bool(args.previous),
                              binary=digest(b.exe))))


if __name__ == '__main__':
    main()
