"""Linux release control. Pass absolute paths to the worker, stock cargo and stock rustc."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

worker, cargo, rustc = (Path(arg).resolve(strict=True) for arg in sys.argv[1:])

def inventory(root):
    return {p.relative_to(root): (p.stat().st_mode, hashlib.sha256(p.read_bytes()).digest())
            for p in root.rglob('*') if p.is_file()}

with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp).resolve()
    project = root / 'project'
    (project / 'leaf/src').mkdir(parents=True)
    (project / 'src').mkdir()
    (project / 'Cargo.toml').write_text('[package]\nname="consumer"\nversion="0.1.0"\nedition="2021"\n[workspace]\n[dependencies]\nleaf={path="leaf"}\n')
    (project / 'leaf/Cargo.toml').write_text('[package]\nname="leaf"\nversion="0.1.0"\nedition="2021"\n')
    leaf = project / 'leaf/src/lib.rs'
    leaf.write_text('pub fn answer()->i32 {42}\n')
    (project / 'src/lib.rs').write_text('#[test] fn fresh(){assert_eq!(leaf::answer(),42);}\n')
    store = project / '.test-store'
    store.mkdir(mode=0o700)
    log = root / 'metrics'
    log.touch(mode=0o600)
    env = dict(PATH=f'{cargo.parent}:/usr/bin:/bin', HOME=os.environ['HOME'], RUSTC=str(rustc),
               CARGO_INCREMENTAL='0', LC_ALL='C', KIRI_NATIVE_METRICS=str(log), KIRI_RUN_ID='1', KIRI_TRY_ID='1')
    def run(label, role, rc=0, extra=None):
        start = log.stat().st_size
        cmd = ([worker, '--project-run', role, store, '--'] if role else []) + [cargo, 'test', '--offline', '--lib']
        q = subprocess.run(cmd, cwd=project, env={**env, **(extra or {})}, capture_output=True)
        assert q.returncode == rc, (label, q.returncode, q.stderr[-1000:])
        if rc == 0: assert b'test fresh ... ok' in q.stdout
        target = project / 'target'
        roster = {p.name: (p.stat().st_mode, hashlib.sha256(p.read_bytes()).digest()) for p in (target/'debug').rglob('*leaf*-*') if p.is_file() and p.suffix in ('.rlib', '.rmeta', '.d')}
        assert roster or rc
        target.rename(root / label)
        phases = [json.loads(row)['phase'] for row in log.read_bytes()[start:].splitlines() if 'phase' in json.loads(row)]
        return q, phases, roster
    _, _, reference = run('stock', None)
    _, phases, output = run('seed', 'writer')
    assert output == reference and 'descriptor_published' in phases, (output, reference, phases)
    # Set owner-write off for the parent and descendants, and verify no object changes.
    for p in [*store.rglob('*'), store]: p.chmod(0o500 if p.is_dir() else 0o400)
    before = inventory(store)
    try:
        _, phases, output = run('hit', 'reader')
        assert output == reference and 'descriptor_hit' in phases and 'binary_dependency_scan' not in phases
        _, phases, _ = run('empty-variable', 'reader', extra={'CONTROL_OPTIONAL_VARIABLE': ''})
        assert 'descriptor_hit' not in phases
        leaf.write_text('pub fn answer()->i32 {43}\n')
        q, phases, _ = run('change', 'reader', 101)
        assert b'test fresh ... FAILED' in q.stdout and 'descriptor_hit' not in phases
        leaf.write_text('#![feature(test)]\npub fn answer()->i32 {42}\n')
        stock, _, _ = run('stock-red', None, 101)
        cold, _, _ = run('reader-red', 'reader', 101)
        assert b'E0554' in stock.stderr and b'E0554' in cold.stderr
        assert inventory(store) == before
    finally:
        store.chmod(0o700)
        for p in store.rglob('*'):
            if p.is_dir(): p.chmod(0o700)
    # The optional discovery pass may not turn a stable-channel compiler error into success.
    q, phases, _ = run('writer-red', 'writer', 101)
    assert b'E0554' in q.stderr and 'descriptor_published' not in phases
    # A refused store is one line on stderr and otherwise plain Cargo.
    leaf.write_text('pub fn answer()->i32 {42}\n')
    for mode, extra in ((0o755, {}), (0o700, {'KIRI_STORE_URL': 'file:///unused'})):
        store.chmod(mode)
        q, phases, _ = run(f'refused-{mode:o}', 'reader', extra=extra)
        assert q.stderr.count(b'kiri: ') == 1 and b'running plain Cargo' in q.stderr and not phases
    secret = 'fixture-value-must-not-be-in-store'
    leaf.write_text('pub fn answer()->i32 {env!("CONTROL_SECRET").len() as i32}\n')
    _, phases, _ = run('env-dep', 'writer', 101, {'CONTROL_SECRET': secret})
    assert 'descriptor_published' not in phases
    assert all(secret.encode() not in p.read_bytes() for p in store.rglob('*') if p.is_file())
    print('stock bytes; empty-reader hit; edits, unset/empty, stable compiler failure, private env-dep controls passed')
