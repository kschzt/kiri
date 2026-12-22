"""Independent acceptance control, not installed or invoked by the worker."""
import os
import pathlib
import shutil
import signal
import subprocess
import sys
import tempfile

worker = pathlib.Path(sys.argv[1]).resolve(strict=True)
rustc = pathlib.Path(sys.argv[2]).absolute()
with tempfile.TemporaryDirectory() as work:
    d = pathlib.Path(work)
    env = os.environ.copy()
    for key in ('RUSTC_WRAPPER', 'RUSTC_WORKSPACE_WRAPPER'):
        env.pop(key, None)
    for name in ('strace', 'gdb', 'lldb', 'python3'):
        shim = d / name
        shim.write_text('#!/bin/sh\ntouch "$OBSERVED"; exit 93\n')
        shim.chmod(0o755)
    env.update(PATH=str(d)+':'+env['PATH'], OBSERVED=str(d/'forbidden'), LOG=str(d/'count'), TOOL=str(rustc))
    compiler = d/'compiler'
    compiler.write_text('#!/bin/sh\nprintf x >> "$LOG"; exec "$TOOL" "$@"\n'); compiler.chmod(0o755)
    driver = [worker, compiler]
    for text, expected in [('fn main() {}', 0), ('fn main() { let _: u32 = "bad"; }', 1)]:
        (d/'unit.rs').write_text(text)
        args = ['unit.rs','--emit=dep-info,link','-o','unit']
        def invoke(cmd):
            for path in ('unit', 'unit.d'):
                (d/path).unlink(missing_ok=True)
            result = subprocess.run(cmd+args, cwd=d, env=env, capture_output=True)
            outputs = {p.name:(p.stat().st_mode, p.read_bytes()) for p in (d/'unit', d/'unit.d') if p.exists()}
            return result.returncode, result.stdout, result.stderr, outputs
        stock = invoke([rustc]); assert stock[0] == expected
        (d/'count').write_bytes(b''); assert invoke(driver) == stock
        assert (d/'count').read_bytes() == b'x'
    raw = subprocess.run([worker, '/usr/bin/printf', '%s', b'raw\xff'], capture_output=True)
    assert (raw.returncode, raw.stdout) == (0,b'raw\xff')
    assert subprocess.run([worker, '/bin/sh', '-c', 'kill -TERM $$']).returncode == -signal.SIGTERM
    assert not (d/'forbidden').exists()
print('stock green/red: bytes, modes, streams, status; one compiler per occurrence; signal and raw argv: passed')
