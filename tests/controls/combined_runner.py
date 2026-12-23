"""Combined runner mode, on Linux with a C compiler:

    python3 -I combined_runner.py WORKER SDK_BIN [reapi+unix:///SOCKET INSTANCE]

Three generated workspaces (a virtual one, a renamed copy, and an unrelated
single-root one) run with the same worker and the same environment. An
independent rustc shim records every compiler start.
"""
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time

worker, sdk = (Path(a).resolve(strict=True) for a in sys.argv[1:3])
remote, instance = sys.argv[3:5] if len(sys.argv) > 3 else (None, '')
top = Path(tempfile.mkdtemp(prefix='combined-runner.')).resolve()

SHIM = '''#!/usr/bin/python3 -I
import json, os, sys
a = sys.argv[1:]
if '--crate-name' in a and '___' not in a:
    with open(os.environ['CONTROL_LOG'], 'a') as f:
        f.write(json.dumps(a) + '\\n')
os.execv(RUSTC, [RUSTC, *a])
'''


def write(p, text):
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(text)


def package(d, name, deps=(), extra=''):
    write(d / 'Cargo.toml', f'[package]\nname="{name}"\nversion="0.1.0"\nedition="2021"\n{extra}\n[dependencies]\n'
          + ''.join(f'{n}={{path="{p}"}}\n' for n, p in deps))


PROFILE = '[profile.test]\nopt-level=2\n[profile.dev]\nopt-level=2\n'


def many(ws, n):
    """Virtual workspace; n maps a role to a crate name."""
    write(ws / 'Cargo.toml', '[workspace]\nresolver="2"\nmembers=["*"]\nexclude=["target"]\n' + PROFILE)
    package(ws / n['leaf'], n['leaf'])
    write(ws / n['leaf'] / 'src/lib.rs', 'mod part;\npub fn number()->i32 {part::PART}\npub fn version()->&\'static str {env!("CARGO_PKG_VERSION")}\n')
    write(ws / n['leaf'] / 'src/part.rs', 'pub const PART: i32 = 42;\n')
    package(ws / n['middle'], n['middle'], [(n['leaf'], f'../{n["leaf"]}')])
    write(ws / n['middle'] / 'src/lib.rs', f'pub fn number()->i32 {{{n["leaf"]}::number()}}\n')
    package(ws / n['clib'], n['clib'], extra='build="build.rs"')
    write(ws / n['clib'] / 'c.c', 'int control_c(void) { return 7; }\n')
    write(ws / n['clib'] / 'build.rs', '''use std::process::Command;
fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    assert!(Command::new("cc").args(["-O2", "-c", "c.c", "-o"]).arg(format!("{out}/c.o")).status().unwrap().success());
    assert!(Command::new("ar").args(["crsD"]).arg(format!("{out}/libcontrolc.a")).arg(format!("{out}/c.o")).status().unwrap().success());
    println!("cargo::rerun-if-changed=c.c");
    println!("cargo::rustc-link-search=native={out}");
    println!("cargo::rustc-link-lib=static=controlc");
}
''')
    write(ws / n['clib'] / 'src/lib.rs', 'extern "C" { fn control_c()->i32; }\npub fn seven()->i32 {unsafe{control_c()}}\n')
    package(ws / n['macros'], n['macros'], extra='[lib]\nproc-macro=true')
    write(ws / n['macros'] / 'src/lib.rs', 'use proc_macro::TokenStream;\n#[proc_macro] pub fn from_file(_: TokenStream)->TokenStream {let p = std::env::var("CARGO_MANIFEST_DIR").unwrap()+"/value.txt"; let v = std::fs::read_to_string(&p).unwrap(); format!("{{{{const _: &str = include_str!({p:?}); {v}}}}}").parse().unwrap()}\n')
    package(ws / n['expands'], n['expands'], [(n['macros'], f'../{n["macros"]}')])
    write(ws / n['expands'] / 'value.txt', '1')
    write(ws / n['expands'] / 'src/lib.rs', f'pub use {n["macros"]}::from_file;\npub fn one()->i32 {{{n["macros"]}::from_file!()}}\n')
    # Reaches the proc macro only through its dependency.
    package(ws / n['above'], n['above'], [(n['expands'], f'../{n["expands"]}')])
    write(ws / n['above'] / 'value.txt', '1')
    write(ws / n['above'] / 'src/lib.rs', f'pub fn one()->i32 {{{n["expands"]}::from_file!()}}\n')
    package(ws / n['asm'], n['asm'])
    write(ws / n['asm'] / 'blob.bin', 'A')
    write(ws / n['asm'] / 'src/lib.rs', 'core::arch::global_asm!(".pushsection .rodata", ".globl control_blob", "control_blob: .incbin \\"%s\\"", ".popsection");\nextern "C" { static control_blob: u8; }\npub fn blob()->u8 {unsafe{control_blob}}\n' % (ws / n['asm'] / 'blob.bin'))
    package(ws / n['app'], n['app'], [(n[r], f'../{n[r]}') for r in ('middle', 'clib', 'above', 'asm')])
    write(ws / n['app'] / 'src/lib.rs', f'''pub fn total()->i32 {{{n["middle"]}::number() + {n["clib"]}::seven() + {n["above"]}::one()}}
#[cfg(test)] mod tests {{
    #[test] fn verdict() {{assert_eq!(super::total(), 50); assert_eq!({n["asm"]}::blob(), b'A');}}
}}
''')
    # Same target name as the library on purpose.
    write(ws / n['app'] / 'src/main.rs', f'fn main() {{println!("{{}}", {n["app"]}::total())}}\n#[test] fn in_main() {{}}\n')
    write(ws / n['app'] / 'tests/outside.rs', f'#[test] fn outside() {{assert_eq!({n["app"]}::total(), 50);}}\n')


def single(ws, n):
    """Unrelated shape: a root package with nested path dependencies and no build script."""
    package(ws, n['app'], [(n['middle'], 'vendor/one')], '[workspace]\nresolver="2"\n' + PROFILE)
    package(ws / 'vendor/one', n['middle'], [(n['leaf'], '../two')])
    package(ws / 'vendor/two', n['leaf'])
    write(ws / 'vendor/two/src/lib.rs', 'mod part;\npub fn number()->i32 {part::PART}\n')
    write(ws / 'vendor/two/src/part.rs', 'pub const PART: i32 = 42;\n')
    write(ws / 'vendor/one/src/lib.rs', f'pub struct Pair<T>(pub T, pub T);\npub fn number()->i32 {{let p = Pair({n["leaf"]}::number(), 8); p.0 + p.1}}\n')
    write(ws / 'src/lib.rs', f'pub fn total()->i32 {{{n["middle"]}::number()}}\n#[test] fn verdict() {{assert_eq!(total(), 50);}}\n')


class Case:
    def __init__(self, label, make, names, shared):
        self.root = top / label
        self.ws, self.n = self.root / 'ws', names
        self.target = self.ws / 'target'
        self.shared, self.count, self.cmd = shared, 0, 'test'
        make(self.ws, names)
        self.app = self.ws / names['app'] if make is many else self.ws
        self.leaf = self.ws / names['leaf'] if make is many else self.ws / 'vendor/two'
        self.many = make is many
        self.state = self.root / 'state'
        self.state.mkdir(mode=0o700)
        shim = self.root / 'rustc'
        shim.write_text(SHIM.replace('RUSTC', repr(str(sdk / 'rustc'))))
        shim.chmod(0o755)
        write(self.root / 'home/config.toml', '[build]\nincremental=false\n')
        self.stock = dict(PATH=f'{sdk}:/usr/bin:/bin', HOME=str(self.root), CARGO_HOME=str(self.root / 'home'),
                          RUSTC=str(shim), LC_ALL='C', TMPDIR=str(self.root))
        self.on = dict(RUSTC_WRAPPER=str(worker), KIRI_RUNNER_MODE='combined', KIRI_STORE_URL=shared, KIRI_STORE_INSTANCE=instance,
                       KIRI_INCREMENTAL_ROOT=str(self.state))
        subprocess.run([sdk / 'cargo', 'generate-lockfile', '--offline'], cwd=self.ws, env=self.stock, check=True, capture_output=True)

    def run(self, extra=None, rc=0, keep=False, args=None):
        """Run one cargo test. Return its output, compiles by crate, and worker events."""
        if not keep and self.target.exists():
            shutil.rmtree(self.target)
        self.count += 1
        log, events = self.root / f'{self.count}.rustc', self.root / f'{self.count}.events'
        env = dict(self.stock, CONTROL_LOG=str(log), KIRI_RUN_ID=str(self.count))
        if extra is not None:
            env.update(self.on, KIRI_NATIVE_METRICS=str(events), **extra)
        q = subprocess.run([sdk / 'cargo', self.cmd, '--offline', '--locked', *(args or ['-p', self.n['app']])],
                           cwd=self.ws, env=env, capture_output=True, text=True)
        assert rc is None or q.returncode == rc, (self.count, extra, q.returncode, q.stdout[-1500:], q.stderr[-3000:])
        self.settle()
        self.argv = [json.loads(s) for s in log.read_text().splitlines()] if log.exists() else []
        self.events = [json.loads(s) for s in events.read_text().splitlines()] if events.exists() else []
        return q

    def settle(self):
        """Wait for uploads that go on after Cargo has ended."""
        mine, deadline = f'KIRI_RUN_ID={self.count}\0'.encode(), time.time() + 120
        home = f'HOME={self.root}\0'.encode()

        def busy():
            for p in Path('/proc').glob('[0-9]*'):
                try:
                    env = (p / 'environ').read_bytes()
                    if mine in env and home in env and b'Z' not in (p / 'stat').read_bytes().rsplit(b')', 1)[1][:3]:
                        return True
                except OSError:
                    pass
        while busy():
            assert time.time() < deadline, 'upload does not end'
            time.sleep(0.01)

    def compiled(self, harness):
        return sorted(a[a.index('--crate-name') + 1] for a in self.argv if ('--test' in a) == harness)

    def phase(self, name):
        return {e['crate'] for e in self.events if e.get('phase') == name and e.get('crate')}

    def harnesses(self, level, size):
        """Every harness ran at `level` with worker state; return state directories."""
        dirs = set()
        rows = [a for a in self.argv if '--test' in a]
        assert len(rows) == size, (size, rows)
        for a in rows:
            opts = [x.split('=', 1)[1] for x in a if re.fullmatch(r'(-C)?opt-level=.*', x)]
            inc = [x.split('incremental=', 1)[1] for x in a if 'incremental=' in x]
            assert opts == [level], (level, opts)
            assert len(inc) == 1 and Path(inc[0]).parent == self.state, inc
            dirs.add(Path(inc[0]))
        assert len(dirs) == size
        for a in self.argv:
            assert '--test' in a or not any('incremental=' in x or x == 'opt-level=0' for x in a if a), a
        return dirs

    def libraries(self):
        found = {str(p.relative_to(self.target)): (hashlib.sha256(p.read_bytes()).hexdigest(), p.stat().st_mode)
                 for p in self.target.rglob('lib*') if p.suffix in ('.rlib', '.rmeta')}
        assert found
        return found

    def edit(self, path, a, b):
        s = path.read_text()
        assert a in s
        path.write_text(s.replace(a, b))


def text(q):
    """rustc's own part of stderr. Units finish in any order."""
    return sorted(s for s in q.stderr.splitlines() if not re.match(' *(Compiling|Checking|Finished|warning: build failed)', s))


def notices(q):
    return sum(s.startswith('kiri:') for s in q.stderr.splitlines())


def objects(dirs):
    return {p.stat().st_ino for d in dirs for p in d.rglob('*.o')}


def key_controls(shared):
    """Inputs outside the crate graph. Each edit must not restore the old library."""
    c = Case('key-' + shared.split(':')[0], single, dict(app='report', middle='shape', leaf='unit'), shared)
    part, lib, real = c.leaf / 'src/part.rs', c.leaf / 'src/lib.rs', c.root / 'rustc'

    def stale(what, change):
        c.run({})
        change()
        want = c.run(rc=None)
        stock = c.libraries()
        got = c.run({}, rc=None)
        assert (got.returncode, c.libraries()) == (want.returncode, stock), 'wrong restore: ' + what

    # RUSTC is a program that starts rustc. Unchanged, it still restores.
    source, script = part.read_text(), real.read_text()
    part.write_text('pub const PART: i32 = if cfg!(control) {43} else {42};\n')
    c.run({})
    c.run({})
    assert c.phase('library_hit') >= {'unit', 'shape'}
    stale('changed RUSTC script', lambda: real.write_text(script.replace("a = sys.argv[1:]", "a = sys.argv[1:]\nif '--crate-name' in a and '___' not in a: a += ['--cfg', 'control']")))
    real.write_text(script)
    # The same script, but what it starts depends on something it reads.
    real.write_text(script.replace("a = sys.argv[1:]", "a = sys.argv[1:]\nif '--crate-name' in a and os.path.exists(%r): a += ['--cfg', 'control']" % str(c.root / 'flag')))
    stale('RUSTC script with outside input', lambda: (c.root / 'flag').write_text(''))
    real.write_text(script)
    # A workspace wrapper from a config file is not named in the environment.
    wrap = c.root / 'wrap'
    wrap.write_text('#!/bin/sh\nexec "$@"\n')
    wrap.chmod(0o755)
    config = c.root / 'home/config.toml'
    saved = config.read_text()
    config.write_text(saved + f'rustc-workspace-wrapper={json.dumps(str(wrap))}\n')
    stale('changed workspace wrapper', lambda: wrap.write_text('#!/bin/sh\nexec "$@" --cfg control\n'))
    config.write_text(saved)
    part.write_text(source)

    # Variables the source reads, also when unset.
    text = lib.read_text()
    lib.write_text(text + 'pub const OWN: Option<&str> = option_env!("CONTROL_OWN");\n')
    for value in ('one', '', 'two'):
        stale(f'variable {value!r}', lambda: c.stock.update(CONTROL_OWN=value))
        c.run({})
        assert 'unit' in c.phase('library_hit')
    del c.stock['CONTROL_OWN']
    lib.write_text(text)

    # Assembler directives work in any letter case.
    text = lib.read_text()
    for word, before, after in (('.incbin', 'A', 'B'), ('.INCBIN', 'A', 'B'), ('.include', '.byte 1', '.byte 2'), ('.INCLUDE', '.byte 1', '.byte 2')):
        blob = c.root / 'blob'
        blob.write_text(before)
        lib.write_text(text + f'core::arch::global_asm!(".pushsection .rodata", "{word} \\"{blob}\\"", ".popsection");\n')
        stale(word, lambda: blob.write_text(after))
    lib.write_text(text)

    # rustc finds the library `sub/x` as DIR/libsub/x.a.
    def archive(n):
        d = c.root / 'native/libsub'
        write(d / 'c.c', f'int control_c(void) {{return {n};}}\n')
        for cmd in (['cc', '-c', 'c.c', '-o', 'c.o'], ['ar', 'crsD', 'controlc.a', 'c.o']):
            subprocess.run(cmd, cwd=d, check=True)
    archive(7)
    lib.write_text(text + '#[link(name="sub/controlc", kind="static")] extern "C" { pub fn control_c()->i32; }\n')
    c.stock['RUSTFLAGS'] = f'-L native={c.root}/native'
    stale('static library in a subdirectory', lambda: archive(8))
    c.run({})
    assert 'unit' in c.phase('library_hit')
    del c.stock['RUSTFLAGS']
    lib.write_text(text)

    # An edit between the end of the compile and the digest of its sources.
    hook = f"if '-Zls=root' in a and '{c.n['leaf']}' in a[-1] and os.path.exists({str(c.root / 'new')!r}): os.rename({str(c.root / 'new')!r}, {str(part)!r})"
    real.write_text(script.replace('a = sys.argv[1:]', 'a = sys.argv[1:]\n' + hook))
    (c.root / 'new').write_text(source.replace('42', '43'))
    c.run({})
    assert '43' in part.read_text(), 'the edit did not happen'
    stock = (c.run(rc=101).returncode, c.libraries())
    assert (c.run({}, rc=None).returncode, c.libraries()) == stock, 'wrong restore: source edited after its compile'
    part.write_text(source)
    real.write_text(script)

    # A writer that dies while it uploads leaves nothing that a reader accepts.
    if shared.startswith('file:'):
        lib.write_text(text + 'pub static BIG: [u8; 1 << 25] = [7; 1 << 25];\n')
        events, cut = c.root / 'cut.events', 0
        for turn in range(8):
            part.write_text(source + '//' + 'x' * turn)  # A new key each time.
            c.run()
            stock = c.libraries()
            events.write_text('')
            shutil.rmtree(c.target)
            env = dict(c.stock, **c.on, CONTROL_LOG=os.devnull, KIRI_NATIVE_METRICS=str(events))
            q = subprocess.Popen([sdk / 'cargo', 'test', '--offline'], cwd=c.ws, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
            while q.poll() is None and not any(p.stat().st_size > 1 << 25 for p in c.target.rglob(f'lib{c.n["leaf"]}*.rlib')):
                time.sleep(0.002)
            time.sleep(0.02 * turn)
            if q.poll() is None:
                os.killpg(q.pid, signal.SIGKILL)
            q.wait()
            rows = [json.loads(s) for s in events.read_text().splitlines()]
            cut += not any(e['phase'] == 'library_published' and e['crate'] == c.n['leaf'] for e in rows)
            c.run({})
            assert c.libraries() == stock, 'wrong restore: interrupted writer'
        assert cut, 'no writer was interrupted'
        lib.write_text(text)
        part.write_text(source)

    # A harness that includes a file through the assembler, on kept state.
    lib, blob = c.app / 'src/lib.rs', c.root / 'blob'
    text = lib.read_text()
    blob.write_text('A')
    lib.write_text('core::arch::global_asm!(".pushsection .rodata", ".globl control_blob", "control_blob: .IncBin \\"%s\\"", ".popsection");\nextern "C" { static control_blob: u8; }\n#[test] fn blob() {assert_eq!(unsafe{control_blob}, b\'A\');}\nfn unused_here() {}\n' % blob + text)
    want = c.run()
    q = c.run({})
    assert len([a for a in c.argv if '--test' in a]) == 2 and q.stderr.count('unused_here') == want.stderr.count('unused_here') > 0
    c.run({})
    assert len([a for a in c.argv if '--test' in a]) == 1, 'compiled twice although marked'
    marker, = c.state.rglob('.kiri.plain')
    marker.unlink()
    c.run({})
    blob.write_text('B')
    assert 'blob ... FAILED' in c.run({}, 101).stdout, 'stale harness'
    marker.unlink(missing_ok=True)
    blob.write_text('A')
    assert 'blob ... ok' in c.run({}).stdout, 'stale harness without the marker'
    # Without the assembler, state is used again.
    lib.write_text(text)
    c.run({})
    assert not marker.exists()
    c.run({})
    c.harnesses('2', 1)
    print(f'{c.root.name}: passed')


def pipeline(shared):
    """Dependents start while a library they need is still generating code."""
    c = Case('early-' + shared.split(':')[0], single, dict(app='report', middle='shape', leaf='unit'), shared)
    real, log = c.root / 'rustc', c.root / 'log'
    # A compiler that reports metadata, then stays busy until the dependent has started.
    real.write_text(f'''#!/usr/bin/python3 -I
import os, subprocess, sys, time
a = sys.argv[1:]
name = a[a.index('--crate-name') + 1] if '--crate-name' in a else ''
open({str(log)!r}, 'a').write(f'start {{name}}\\n')
if name == 'unit':
    q = subprocess.Popen([{str(sdk / 'rustc')!r}, *a], stderr=subprocess.PIPE)
    for line in q.stderr:
        os.write(2, line)
        if b'.rmeta' in line:
            end = time.time() + 20
            while 'start shape' not in open({str(log)!r}).read() and time.time() < end:
                time.sleep(0.01)
            open({str(log)!r}, 'a').write('end unit\\n')
    sys.exit(q.wait())
os.execv({str(sdk / 'rustc')!r}, ['rustc', *a])
''')
    for extra in (None, {}):
        log.write_text('')
        c.run(extra)
        rows = log.read_text().splitlines()
        assert rows.index('start shape') < rows.index('end unit'), ('dependents wait for the whole library', extra)
    assert c.phase('library_published') >= {'unit', 'shape'}
    print(f'{c.root.name}: passed')


def killed(shared):
    """A compiler ended by a signal looks the same through the worker as without it."""
    c = Case('killed-' + shared.split(':')[0], single, dict(app='report', middle='shape', leaf='unit'), shared)
    # A compiler that is killed in the chosen unit, and a caller that notes how the worker ended.
    real, seen, caller = c.root / 'rustc', c.root / 'seen', c.root / 'caller'
    real.write_text(f'''#!/usr/bin/python3 -I
import os, sys
a = sys.argv[1:]
if '--crate-name' in a and a[a.index('--crate-name') + 1] == os.environ.get('KILL_UNIT'):
    os.kill(os.getpid(), int(os.environ['KILL_WITH']))
os.execv({str(sdk / 'rustc')!r}, ['rustc', *a])
''')
    caller.write_text(f'''#!/usr/bin/python3 -I
import os, subprocess, sys
rc = subprocess.call([{str(worker)!r}, *sys.argv[1:]])
if rc < 0:
    open({str(seen)!r}, 'a').write(f'{{rc}}\\n')
    os.kill(os.getpid(), -rc)
sys.exit(rc)
''')
    caller.chmod(0o755)
    for sig, name in ((9, 'SIGKILL'), (15, 'SIGTERM')):
        # `shape` is a library; `report` is the harness.
        for unit in ('shape', 'report'):
            kill = dict(KILL_UNIT=unit, KILL_WITH=str(sig))
            seen.write_text('')
            q = c.run(dict(kill, RUSTC_WRAPPER=str(caller)), 101)
            # Cargo compiles `report` twice, as a library and as a harness.
            assert set(seen.read_text().split()) == {str(-sig)}, (unit, name, seen.read_text())
            assert f'(signal: {sig}, {name}' in q.stderr, q.stderr
            assert unit not in c.phase('library_published'), c.events
            c.run({})
            assert 'shape' not in c.phase('library_hit') or unit == 'report', 'restored from a killed compile'
            shutil.rmtree(c.state)
            c.state.mkdir()
            c.edit(c.ws / 'vendor/one/src/lib.rs', 'pub fn', f'// {unit} {sig}\npub fn')
    print(f'{c.root.name}: passed')


def facts(ws, n):
    """fact -> mac (proc macro) -> uses (build script) -> top -> app"""
    write(ws / 'Cargo.toml', '[workspace]\nresolver="2"\nmembers=["*"]\nexclude=["target","declared","elsewhere"]\n' + PROFILE)
    package(ws / 'fact', 'fact')
    write(ws / 'fact/src/lib.rs', 'pub fn fact()->i32 {1}\n')
    package(ws / 'mac', 'mac', [('fact', '../fact')], '[lib]\nproc-macro=true\n[features]\nmore=[]')
    write(ws / 'mac/src/lib.rs', '''use proc_macro::TokenStream;
#[proc_macro_derive(Facts)] pub fn facts(_: TokenStream)->TokenStream {
    let d = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let mut names: Vec<_> = std::fs::read_dir(format!("{d}/data")).unwrap().map(|e| e.unwrap().file_name()).collect();
    names.sort();
    let tracked = format!("{d}/../tracked.txt");
    let quiet = ["../declared.txt", "../declared/a", "link/a"].map(|p| std::fs::read_to_string(format!("{d}/{p}")).ok());
    let v = format!("{quiet:?} {:?} {} {} source-1 {names:?} {:?} {:?} {:?}", std::env::var("DECLARED"), fact::fact(), cfg!(feature = "more"),
        std::fs::read_to_string(format!("{d}/Cargo.toml")).unwrap(), std::env::var("CARGO_PKG_DESCRIPTION"), std::fs::read_to_string(&tracked).unwrap());
    format!("pub const FACTS: &str = {v:?}; const _: &str = include_str!({tracked:?});").parse().unwrap()
}
''')
    write(ws / 'tracked.txt', '1')
    package(ws / 'uses', 'uses', [('mac', '../mac')], 'build="build.rs"\ndescription="one"')
    write(ws / 'uses/data/a', '')
    write(ws / 'uses/build.rs', 'fn main() {println!("cargo::rerun-if-changed=data\\ncargo:rerun-if-changed=../declared.txt\\ncargo::rerun-if-changed=../declared\\ncargo::rerun-if-env-changed=DECLARED\\ncargo::rustc-env=FROM_SCRIPT={}", std::fs::read_to_string("../script.txt").unwrap())}\n')
    write(ws / 'script.txt', '1')
    write(ws / 'declared.txt', '1')
    write(ws / 'declared/a', '1')
    write(ws / 'elsewhere/a', '1')
    (ws / 'uses/link').symlink_to('../elsewhere')
    (ws / 'uses/data/loop').symlink_to('..')
    write(ws / 'uses/src/lib.rs', 'pub use mac::Facts;\n#[derive(Facts)] pub struct S;\npub fn facts()->String {format!("{FACTS} {}", env!("FROM_SCRIPT"))}\n')
    package(ws / 'top', 'top', [('uses', '../uses')])
    write(ws / 'top/data/a', '')
    write(ws / 'top/src/lib.rs', '#[derive(uses::Facts)] pub struct T;\npub fn facts()->String {format!("{FACTS} {}", uses::facts())}\n')
    package(ws / 'app', 'app', [('top', '../top')])
    write(ws / 'app/src/lib.rs', '#[test] fn shows() {assert!(!top::facts().is_empty());}\n')


def macro_controls(shared):
    """A library that loads a proc macro is restored, and not after its inputs change."""
    c = Case('macro-' + shared.split(':')[0], facts, dict(app='app', leaf='uses'), shared)
    ws = c.ws

    def change(path, a, b):
        return lambda: c.edit(ws / path, a, b)
    for what, act, same in (
            ('tracked file', change('tracked.txt', '1', '2'), set()),
            ('manifest', change('uses/Cargo.toml', '[dependencies]', '[package.metadata.x]\ny=1\n[dependencies]'), set()),
            ('package description', change('uses/Cargo.toml', 'one', 'two'), set()),
            ('macro source', change('mac/src/lib.rs', 'source-1', 'source-2'), set()),
            ('macro dependency', change('fact/src/lib.rs', '{1}', '{2}'), set()),
            ('macro feature', change('uses/Cargo.toml', '"../mac"', '"../mac",features=["more"]'), set()),
            ('new file in the package', lambda: write(ws / 'uses/data/b', ''), set()),
            ('file the build script watches', change('declared.txt', '1', '2'), set()),
            ('directory the build script watches', change('declared/a', '1', '2'), set()),
            ('variable the build script watches', lambda: c.stock.update(DECLARED='1'), set()),
            ('linked directory in the package', change('elsewhere/a', '1', '2'), set()),
            ('file under a directory named target', lambda: write(ws / 'uses/data/target/c', ''), set()),
            ('variable from the build script', lambda: write(ws / 'script.txt', '2'), set()),
            ('unrelated variables', lambda: c.stock.update(RUST_BACKTRACE='1', RUST_TEST_THREADS='2', RUST_LOG='error', LANG='C.UTF-8', LC_ALL='C.UTF-8'), {'uses', 'top'}),
            ('same compiler elsewhere', lambda: c.stock.update(RUSTC=shutil.copy(c.stock['RUSTC'], c.root / 'other')), {'uses', 'top'}),
            ('test and text of the package', lambda: (write(ws / 'top/tests/t.rs', ''), write(ws / 'top/NOTES.md', '')), {'uses', 'top'}),
            ('file of another package', lambda: write(ws / 'app/data/b', ''), {'uses', 'top'})):
        c.run({})
        c.run({})
        assert c.phase('library_hit') >= {'uses', 'top'}, [e for e in c.events if e.get('phase') == 'library_miss']
        act()
        c.run()
        stock = c.libraries()
        c.run({})
        assert c.libraries() == stock, 'wrong restore: ' + what
        assert c.phase('library_hit') & {'uses', 'top'} >= same, what
    # Two branches with different files do not take turns missing.
    lib, texts = ws / 'uses/src/lib.rs', []
    for extra in ('', 'mod only_here;\n'):
        texts.append((ws / 'uses/src/lib.rs').read_text() + extra)
    for turn in range(2):
        for text in texts:
            lib.write_text(text)
            other = ws / 'uses/src/only_here.rs'
            write(other, '') if 'only_here' in text else other.unlink(missing_ok=True)
            c.run({})
            assert not turn or 'uses' in c.phase('library_hit'), 'branches evict each other'
    print(f'{c.root.name}: passed')


def same(c, what, hits=(), misses=(), args=None):
    """The worker gives what plain Cargo gives: status, libraries and messages."""
    want = c.run(rc=None, args=args)
    stock = c.libraries()
    got = c.run({}, rc=None, args=args)
    assert (got.returncode, c.libraries()) == (want.returncode, stock), 'wrong restore: ' + what
    # Cargo counts a message for one unit and its duplicate for the other, by who ends first.
    a, b = ([s for s in text(q) if not re.search(r'generated \d+ (warning|error)|\(\d+ duplicate', s)] for q in (got, want))
    assert a == b, (what, got.stderr, want.stderr)
    found = c.phase('library_hit')
    assert found >= set(hits) and not found & set(misses), (what, found, [(e['crate'], e['reason']) for e in c.events if 'reason' in e])


def gate_controls(shared):
    """Another wrapper starts the worker, and RUSTC is not set."""
    c = Case('gate-' + shared.split(':')[0], single, dict(app='report', middle='shape', leaf='unit'), shared)
    libs, watcher = {'unit', 'shape'}, c.root / 'watcher'
    watcher.write_text(f'''#!/usr/bin/python3 -I
import os, subprocess, sys
on = os.environ.get('KIRI_RUNNER_MODE')
sys.exit(subprocess.run([*([{str(worker)!r}] if on else []), {str(sdk / 'rustc')!r}, *sys.argv[2:]], close_fds=False).returncode)
''')
    watcher.chmod(0o755)
    seat = dict(c.stock, RUSTC=str(sdk / 'rustc')), c.on
    gate = {k: v for k, v in c.stock.items() if k != 'RUSTC'}, dict(c.on, RUSTC_WRAPPER=str(watcher))
    for turn, (first, second) in enumerate(((seat, gate), (gate, seat))):
        (c.leaf / 'src/part.rs').write_text(f'pub const PART: i32 = 42 + {turn} * 0;\n')
        c.stock, c.on = first
        same(c, 'first job', misses=libs)
        c.stock, c.on = second
        same(c, 'second job', hits=libs)
    c.stock, c.on = gate
    q = c.run(dict(KIRI_STORE_URL=f'reapi+unix://{c.root}/absent'))
    assert notices(q) == 1, q.stderr
    print(f'{c.root.name}: passed')


def target_controls(shared):
    """Release builds with --target naming the host."""
    c = Case('target-' + shared.split(':')[0], facts, dict(app='app', leaf='uses'), shared)
    c.cmd = 'build'
    c.stock['CARGO_PROFILE_RELEASE_STRIP'] = 'symbols'
    build = ['--release', '--workspace', '--lib']
    host = re.search('host: (.*)', subprocess.check_output([sdk / 'rustc', '-vV'], text=True))[1]
    # `fact` is built for the host here, below the macro.
    same(c, 'no target', misses={'fact', 'uses', 'top'}, args=build)
    args = [*build, '--target', host]
    same(c, 'first with a target', hits={'fact'}, misses={'uses', 'top'}, args=args)
    same(c, 'second with a target', hits={'fact', 'uses', 'top', 'app'}, args=args)
    c.edit(c.ws / 'fact/src/lib.rs', '{1}', '{2}')
    same(c, 'edit', misses={'fact', 'uses', 'top'}, args=args)
    print(f'{c.root.name}: passed')


def check_controls(shared):
    """cargo check and Clippy: metadata and every message."""
    c = Case('check-' + shared.split(':')[0], facts, dict(app='app', leaf='uses'), shared)
    ws, every, args = c.ws, {'fact', 'uses', 'top', 'app'}, ['--workspace', '--all-targets']
    lib, conf = ws / 'uses/src/lib.rs', ws / 'clippy.toml'
    lib.write_text(lib.read_text() + 'fn unused_one() {}\npub fn many(_: i32, _: i32, _: i32)->i32 {return 1;}\n')
    write(ws / 'app/src/main.rs', 'fn main() {}\nfn unused_two() {}\n')
    manifest = ws / 'uses/Cargo.toml'
    manifest.write_text(manifest.read_text() + '[lints]\nworkspace=true\n')
    root = (ws / 'Cargo.toml').read_text()
    # A test with a macro that may read what lies next to the tests.
    c.edit(ws / 'app/Cargo.toml', '[dependencies]\n', '[dependencies]\nuses={path="../uses"}\n')
    write(ws / 'app/data/a', '')
    write(ws / 'app/tests/reads.rs', '#[derive(uses::Facts)] pub struct T;\n#[test] fn reads() {assert!(!FACTS.is_empty());}\n')

    def lints(s):
        (ws / 'Cargo.toml').write_text(root + '[workspace.lints.rust]\n' + s)
    lints('')
    subprocess.run([sdk / 'cargo', 'generate-lockfile', '--offline'], cwd=ws, env=c.stock, check=True, capture_output=True)
    config = c.root / 'home/config.toml'
    saved = config.read_text()

    def flags(s):
        config.write_text(saved + s)
    for c.cmd in ('check', 'clippy'):
        def step(what, act=lambda: None, a=args):
            act()
            same(c, what, misses={'uses'}, args=a)
            same(c, what, hits=every - ({'uses'} if 'error' in what else set()), args=a)
        lints('')
        step(c.cmd)
        q = c.run({}, args=args)
        assert 'unused_one' in q.stderr and 'unused_two' in q.stderr
        # Nothing of these units is compiled again, tests and binaries included.
        assert not {a[a.index('--crate-name') + 1] for a in c.argv if '--emit=dep-info,metadata' in a} - {'mac'}, c.argv
        step('lint in the manifest', lambda: lints('dead_code="allow"\n'))
        step('lint in RUSTFLAGS', lambda: flags('rustflags=["-Wunused-results"]\n'))
        flags('')
        lints('dead_code="deny"\n')
        for _ in range(2):
            same(c, 'denied lint', misses={'uses'}, args=args)
            assert c.run({}, 101, args=args).returncode == 101
        lints('')
        write(ws / f'app/tests/{c.cmd}.txt', '')
        # The tests and the binary of that package are compiled again, its library is not.
        same(c, 'file next to the tests', hits={'uses', 'top', 'app'}, args=args)
        assert c.phase('library_miss') == {'reads', 'app'}, c.phase('library_miss')
        step('edit', lambda: c.edit(lib, 'return 1', 'return 11'))
    step('clippy.toml', lambda: conf.write_text('too-many-arguments-threshold=2\n'))
    assert 'too many arguments' in c.run({}, args=args).stderr
    step('changed clippy.toml', lambda: conf.write_text('too-many-arguments-threshold=9\n'))
    step('nearer clippy.toml', lambda: write(ws / 'uses/.clippy.toml', 'too-many-arguments-threshold=1\n'))
    write(c.root / 'conf/clippy.toml', 'too-many-arguments-threshold=8\n')
    step('CLIPPY_CONF_DIR', lambda: c.stock.update(CLIPPY_CONF_DIR=str(c.root / 'conf')))
    step('Clippy arguments', a=[*args, '--', '-Aclippy::needless_return'])
    step('other Clippy arguments', a=[*args, '--', '-Wclippy::missing_const_for_fn'])
    # These lints look at the manifests of all packages.
    more = [*args, '--', '-Wclippy::cargo']
    for _ in range(2):
        same(c, 'package lints', misses=every, args=more)
    print(f'{c.root.name}: passed')


def control(label, make, names, shared):
    c = Case(label, make, names, shared)
    n, size = names, 3 if make is many else 1
    libs = {n['leaf'], n['middle']} | ({n[k] for k in ('clib', 'expands', 'above')} if c.many else set())
    local = {n[k] for k in ('asm', 'macros')} if c.many else set()
    lib, part = c.app / 'src/lib.rs', c.leaf / 'src/part.rs'

    c.run()
    stock, stock_argv = c.libraries(), sorted(c.argv)
    c.run(dict(KIRI_RUNNER_MODE='off', KIRI_HARNESS_OPT0='1'))
    assert sorted(c.argv) == stock_argv and c.libraries() == stock and not c.events and not any(c.state.iterdir())

    c.run({})
    assert c.phase('library_published') >= libs, [(e['crate'], e['reason']) for e in c.events if e.get('phase') == 'library_local']
    assert not c.phase('library_published') & local, c.events
    assert c.libraries() == stock
    c.harnesses('2', size)

    # A new job: empty target, populated store, one edit.
    c.edit(lib, 'pub fn total', '// one\npub fn total')
    q = c.run({})
    assert 'verdict ... ok' in q.stdout and not notices(q)
    assert c.phase('library_hit') >= libs and not set(c.compiled(False)) & libs, c.compiled(False)
    assert {k: v for k, v in c.libraries().items() if n['app'] not in k} == {k: v for k, v in stock.items() if n['app'] not in k}
    first = c.harnesses('2', size)
    before = objects(first)
    c.edit(lib, '// one', '// two')
    c.run({})
    assert c.harnesses('2', size) == first
    reused = len(before & objects(first))
    assert reused, 'no incremental objects reused'

    # The switch, on the target of the previous job.
    for value, level in (('1', '0'), (None, '2'), ('1', '0'), ('', '2'), ('yes', '2'), ('0', '2')):
        extra = {} if value is None else dict(KIRI_HARNESS_OPT0=value)
        c.run(extra, keep=True)
        assert not c.compiled(False), c.compiled(False)
        dirs = c.harnesses(level, size)
        assert dirs.isdisjoint(first) if level == '0' else dirs == first
        q = c.run(extra, keep=True)
        assert not c.argv and 'verdict ... ok' in q.stdout
    c.run(dict(KIRI_HARNESS_OPT0='1'))
    c.harnesses('0', size)
    assert c.phase('library_hit') >= libs

    # A seat job with the switch, then gate jobs without it: same store and state
    # root, with a new target, the seat's target, and the worker off or absent.
    seat = dict(KIRI_HARNESS_OPT0='1')
    for gate, keep in (({}, False), ({}, True), (dict(KIRI_RUNNER_MODE='off'), True), (None, True)):
        c.run(seat)
        fast = c.harnesses('0', size)
        assert not any(e.get('phase') == 'library_published' and e['role'] == 'test_harness' for e in c.events)
        c.run(gate, keep=keep)
        rows = [a for a in c.argv if '--test' in a]
        assert len(rows) == size and all('opt-level=2' in a and not any('opt-level=0' in x for x in a) for a in rows)
        assert not any(str(d) in x for d in fast for a in rows for x in a)
        if gate == {}:
            assert c.harnesses('2', size) == first

    # Changed dependency, also in a second module file.
    c.edit(part, '42', '43')
    q = c.run({}, 101)
    assert 'verdict ... FAILED' in q.stdout
    assert {n['leaf'], n['middle']} <= set(c.compiled(False)) and n['leaf'] not in c.phase('library_hit')
    q = c.run({}, 101, keep=True)
    assert 'verdict ... FAILED' in q.stdout and not c.argv
    c.edit(part, '43', '42')
    # A second candidate for the same module is an error in rustc.
    write(c.leaf / 'src/part/mod.rs', '')
    assert 'E0761' in c.run({}, 101).stderr
    shutil.rmtree(c.leaf / 'src/part')

    # Compiler errors in the harness and in a stored library.
    for path in (lib, part):
        good = path.read_text()
        path.write_text(good + 'pub fn broken()->i32 {"text"}\n')
        want = c.run(rc=101)
        got = c.run({}, 101)
        assert 'E0308' in got.stderr and text(got) == text(want), (got.stderr, want.stderr)
        path.write_text(good)

    if c.many:
        # A macro's input, a file that rustc does not report, and a native archive.
        for path, a, b in ((c.ws / n['above'] / 'value.txt', '1', '2'), (c.ws / n['asm'] / 'blob.bin', 'A', 'B'),
                           (c.ws / n['clib'] / 'c.c', '7', '8')):
            c.edit(path, a, b)
            assert 'verdict ... FAILED' in c.run({}, 101).stdout, path
            c.edit(path, b, a)

    # Stores that are absent, silent, or damaged.
    q = c.run(dict(KIRI_STORE_URL=f'reapi+unix://{c.root}/absent'))
    assert notices(q) == 1, q.stderr
    assert not c.phase('library_hit') and c.phase('library_store_error')
    assert not c.phase('library_published'), 'published without a store'
    silent = socket.socket(socket.AF_UNIX)
    silent.bind(str(c.root / 'silent'))
    silent.listen(64)
    q = c.run(dict(KIRI_STORE_URL=f'reapi+unix://{c.root}/silent'))
    assert notices(q) == 1, q.stderr
    assert not c.phase('library_hit')
    silent.close()
    front = dict(KIRI_LOCAL_STORE=str(c.root / 'front'))
    (c.root / 'front').mkdir(mode=0o700)
    c.run(front)
    c.run(dict(front, KIRI_STORE_URL=f'reapi+unix://{c.root}/absent'))
    assert c.phase('library_hit') >= libs and {e['tier'] for e in c.events if e.get('phase') == 'library_hit'} == {'local'}
    for p in (c.root / 'front/objects').iterdir():
        p.write_bytes(b'?' * p.stat().st_size)
    c.run(dict(front, KIRI_STORE_URL=''))
    assert not c.phase('library_hit') and set(c.compiled(False)) >= libs
    c.run(front)
    assert c.phase('library_hit') >= libs

    q = c.run(dict(KIRI_INCREMENTAL_ROOT=str(c.root / 'silent/missing'), KIRI_HARNESS_OPT0='1'))
    assert notices(q) == 1 and all('incremental=' not in x for a in c.argv for x in a)
    q = c.run(dict(KIRI_RUNNER_MODE='typo'))
    got = sorted(c.argv)
    c.run()
    assert notices(q) == 1 and got == sorted(c.argv)

    # The whole workspace: every harness gets its own state.
    c.run({}, args=['--workspace'])
    if c.many:
        # Its own source uses .incbin: compiled with state, then again without.
        own = [a for a in c.argv if '--test' in a and a[a.index('--crate-name') + 1] == n['asm']]
        assert [any('incremental=' in x for x in a) for a in own] == [True, False], own
        c.argv = [a for a in c.argv if a not in own]
    total = len([a for a in c.argv if '--test' in a])
    c.harnesses('2', total)
    used = sum(p.stat().st_blocks * 512 for p in c.state.rglob('*') if p.is_file())
    print(f'{label}: passed; {len(libs)} libraries restored, {reused} objects reused, {c.count} cargo runs, '
          f'{total} workspace harnesses, {len(list(c.state.iterdir()))} state directories, {used >> 10} KiB')


ROLES = ('leaf', 'middle', 'clib', 'macros', 'expands', 'above', 'asm', 'app')
try:
    stores = [('file', f'file://{top}/shared')] + ([('reapi', remote)] if remote else [])
    (top / 'shared').mkdir(mode=0o700)
    for kind, url in stores:
        pipeline(url)
        killed(url)
        key_controls(url)
        macro_controls(url)
        gate_controls(url)
        target_controls(url)
        check_controls(url)
        control(f'{kind}-first', many, {r: r + '_a' for r in ROLES}, url)
        control(f'{kind}-renamed', many, dict(zip(ROLES, ('oak', 'elm', 'ash', 'fir', 'yew', 'bay', 'bud', 'fig'))), url)
        control(f'{kind}-unrelated', single, dict(app='report', middle='shape', leaf='unit'), url)
except BaseException:
    print('kept', top, file=sys.stderr)
    raise
shutil.rmtree(top)
