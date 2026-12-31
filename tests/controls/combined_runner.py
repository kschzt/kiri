"""Combined runner mode, on Linux or macOS with a C compiler:

    python3 -I combined_runner.py WORKER SDK_BIN [reapi+unix:///SOCKET INSTANCE] [CASE...]

Three generated workspaces (a virtual one, a renamed copy, and an unrelated
single-root one) run with the same worker and the same environment. An
independent rustc shim records every compiler start.
"""
import contextlib
from functools import partial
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
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from machine import *

worker, sdk = (Path(a).resolve(strict=True) for a in sys.argv[1:3])
# `kiri` starts Cargo itself; any other name is only the compiler wrapper.
front = worker if worker.name == 'kiri' else sdk / 'cargo'
remote, instance, *chosen = sys.argv[3:] if '://' in ''.join(sys.argv[3:4]) else (None, '', *sys.argv[3:])
top = Path(tempfile.mkdtemp(prefix='combined-runner.', dir=TEMPORARY)).resolve()

SHIM = '''#!/usr/bin/python3 -I
import json, os, sys
a = sys.argv[1:]
if '--crate-name' in a and '___' not in a:
    with open(os.environ['CONTROL_LOG'], 'a') as f:
        f.write(json.dumps(a) + '\\n')
os.execv(RUSTC, [RUSTC, *a])
'''
# Crashes when `low` has incremental state and the file `crash` says when to, and perhaps which.
CRASH = '''import glob, subprocess
root = [v[12:] for v in a if v.startswith('incremental=')]
flag = os.path.dirname(os.path.realpath(sys.argv[0])) + '/crash'
if root and 'low' in a and os.path.exists(flag):
    when, which = (open(flag).read() + ' s-*-*-*').split()[:2]
    if glob.glob(root[0] + '/low-*/' + which):
        if when == 'late':
            subprocess.run([RUSTC, *a], check=True, close_fds=False)
        sys.exit(101)
'''


def write(p, text):
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(text)


def package(d, name, deps=(), extra=''):
    write(d / 'Cargo.toml', f'[package]\nname="{name}"\nversion="0.1.0"\nedition="2021"\n{extra}\n[dependencies]\n'
          + ''.join(f'{n}={{path="{p}"}}\n' for n, p in deps))


# A harness that reads this is never restored: each job sets another value.
# host_links.py tests harnesses that are.
TURN = '#[cfg(test)] const _: Option<&str> = option_env!("CONTROL_TURN");\n'
PROFILE = '[profile.test]\nopt-level=2\n[profile.dev]\nopt-level=2\n'
ARCHIVE = '''use std::process::Command;
fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    assert!(Command::new("cc").args(["-O2", "-c", "c.c", "-o"]).arg(format!("{out}/c.o")).status().unwrap().success());
    assert!(Command::new("ar").env("ZERO_AR_DATE", "1").args(["CRS"]).arg(format!("{out}/libcontrolc.a")).arg(format!("{out}/c.o")).status().unwrap().success());
    println!("cargo::rerun-if-changed=c.c");
    println!("cargo::rustc-link-search=native={out}");
    println!("cargo::rustc-link-lib=static=controlc");
}
'''.replace('CRS', CRS)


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
    write(ws / n['clib'] / 'build.rs', ARCHIVE)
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
    write(ws / n['asm'] / 'src/lib.rs', 'core::arch::global_asm!(".pushsection ' + RODATA + '", ".globl ' + C + 'control_blob", "' + C + 'control_blob: .incbin \\"%s\\"", ".popsection");\nextern "C" { static control_blob: u8; }\npub fn blob()->u8 {unsafe{control_blob}}\n' % (ws / n['asm'] / 'blob.bin'))
    package(ws / n['app'], n['app'], [(n[r], f'../{n[r]}') for r in ('middle', 'clib', 'above', 'asm')])
    write(ws / n['app'] / 'src/lib.rs', f'''pub fn total()->i32 {{{n["middle"]}::number() + {n["clib"]}::seven() + {n["above"]}::one()}}
#[cfg(test)] mod tests {{
    const _: Option<&str> = option_env!("CONTROL_TURN");
    #[test] fn verdict() {{assert_eq!(super::total(), 50); assert_eq!({n["asm"]}::blob(), b'A');}}
}}
''')
    # Same target name as the library on purpose.
    write(ws / n['app'] / 'src/main.rs', f'fn main() {{println!("{{}}", {n["app"]}::total())}}\n#[test] fn in_main() {{}}\n' + TURN)
    write(ws / n['app'] / 'tests/outside.rs', f'#[test] fn outside() {{assert_eq!({n["app"]}::total(), 50);}}\n' + TURN)


def single(ws, n):
    """Unrelated shape: a root package with nested path dependencies and no build script."""
    package(ws, n['app'], [(n['middle'], 'vendor/one')], '[workspace]\nresolver="2"\n' + PROFILE)
    package(ws / 'vendor/one', n['middle'], [(n['leaf'], '../two')])
    package(ws / 'vendor/two', n['leaf'])
    write(ws / 'vendor/two/src/lib.rs', 'mod part;\npub fn number()->i32 {part::PART}\n')
    write(ws / 'vendor/two/src/part.rs', 'pub const PART: i32 = 42;\n')
    write(ws / 'vendor/one/src/lib.rs', f'pub struct Pair<T>(pub T, pub T);\npub fn number()->i32 {{let p = Pair({n["leaf"]}::number(), 8); p.0 + p.1}}\n')
    write(ws / 'src/lib.rs', f'pub fn total()->i32 {{{n["middle"]}::number()}}\n#[test] fn verdict() {{assert_eq!(total(), 50);}}\n' + TURN)


def members(rlib):
    """Contents of an archive. rustc puts a new random word in the object names of each incremental compile."""
    data, at, long, found = rlib.read_bytes(), 8, b'', []
    while at < len(data):
        name, size = data[at:at + 16].strip(), int(data[at + 48:at + 58])
        body, at = data[at + 60:at + 60 + size], at + 60 + size + size % 2
        if name == b'//':
            long = body
        elif name != b'/':
            if name.startswith(b'#1/'):  # macOS: the name comes before the contents.
                n = int(name[3:])
                name, body = body[:n].rstrip(b'\0'), body[n:]
            else:
                name = long[int(name[1:]):].split(b'/\n')[0] if name[1:].isdigit() else name.rstrip(b'/')
            if name.startswith(b'__.SYMDEF'):
                continue
            name, body = (re.sub(rb'\.\w+\.rcgu\.o', b'', b) for b in (name, body))
            found.append((name, hashlib.sha256(body).hexdigest()))
    return sorted(found)


class Case:
    def __init__(self, label, make, names, shared):
        self.root = top / label
        self.ws, self.n = self.root / 'ws', names
        self.target = self.ws / 'target'
        self.shared, self.count, self.cmd, self.steady = shared, 0, 'test', False
        make(self.ws, names)
        self.app = self.ws / names['app'] if make is many else self.ws
        self.leaf = self.ws / names['leaf'] if make is many else self.ws / 'vendor/two'
        self.many = make is many
        self.machine = None
        shim = self.root / 'rustc'
        shim.write_text(SHIM.replace('RUSTC', repr(str(sdk / 'rustc'))))
        shim.chmod(0o755)
        write(self.root / 'home/config.toml', '[build]\nincremental=false\n')
        self.stock = dict(PATH=f'{sdk}:/usr/bin:/bin', HOME=str(self.root), CARGO_HOME=str(self.root / 'home'),
                          RUSTC=str(shim), LC_ALL='C', TMPDIR=str(self.root))
        self.on = dict(RUSTC_WRAPPER=str(worker), KIRI_STORE_URL=shared, KIRI_STORE_INSTANCE=instance)
        subprocess.run([sdk / 'cargo', 'generate-lockfile', '--offline'], cwd=self.ws, env=self.stock, check=True, capture_output=True)

    def run(self, extra=None, rc=0, keep=False, args=None, again=False):
        """Run one cargo test. Return its output, compiles by crate, and worker events."""
        if not keep and self.target.exists():
            shutil.rmtree(self.target)
        self.count += 1
        self.turn = self.turn if again else 0 if self.steady else self.count
        # The store that `kiri` keeps by itself starts empty each time. A machine that keeps its
        # target also remembers what it did.
        empty_own_store(self.root, 'store' if keep else '')
        log, events = self.root / f'{self.count}.rustc', self.root / f'{self.count}.events'
        env = dict(self.stock, CONTROL_LOG=str(log), KIRI_RUN_ID=str(self.count), CONTROL_TURN=str(self.turn))
        if extra is not None:
            env.update(self.on, KIRI_NATIVE_METRICS=str(events), **extra)
        # Another wrapper that a case puts in front of the worker stays in charge.
        program = front if env.get('RUSTC_WRAPPER') == str(worker) else sdk / 'cargo'
        q = subprocess.run([program, self.cmd, '--offline', '--locked', *(args or ['-p', self.n['app']])],
                           cwd=self.ws, env=env, capture_output=True, text=True)
        assert rc is None or q.returncode == rc, (self.count, extra, q.returncode, q.stdout[-1500:], q.stderr[-3000:])
        self.settle()
        self.argv = [json.loads(s) for s in log.read_text().splitlines()] if log.exists() else []
        self.events = [json.loads(s) for s in events.read_text().splitlines()] if events.exists() else []
        return q

    def use(self, machine):
        """Put the target directory that this machine kept in place, or none."""
        if self.target.exists():
            self.target.rename(self.root / f'target-{self.machine}')
        self.machine = machine
        if (self.root / f'target-{machine}').exists():
            (self.root / f'target-{machine}').rename(self.target)

    def settle(self):
        """Wait for uploads that go on after Cargo has ended."""
        deadline = time.time() + 120
        while running((f'KIRI_RUN_ID={self.count}', f'HOME={self.root}')):
            assert time.time() < deadline, 'upload does not end'
            time.sleep(0.01)

    def compiled(self, harness):
        return sorted(a[a.index('--crate-name') + 1] for a in self.argv if ('--test' in a) == harness)

    def phase(self, name):
        return {e['crate'] for e in self.events if e.get('phase') == name and e.get('crate')}

    def harnesses(self):
        return len(self.compiled(True))

    def libraries(self):
        found = {str(p.relative_to(self.target)): (hashlib.sha256(p.read_bytes()).hexdigest(), p.stat().st_mode)
                 for p in self.target.rglob('lib*') if p.suffix in ('.rlib', '.rmeta')}
        assert found
        return found

    def contents(self):
        """The libraries, without the random part of names from incremental compiles."""
        return {str(p.relative_to(self.target)): members(p) if p.suffix == '.rlib' else hashlib.sha256(p.read_bytes()).hexdigest()
                for p in (self.target / 'debug').rglob('lib*') if p.suffix in ('.rlib', '.rmeta')}

    def edit(self, path, a, b):
        s = path.read_text()
        assert a in s
        path.write_text(s.replace(a, b))


def text(q):
    """rustc's own part of stderr. Units finish in any order, and after a failure Cargo may or may not name a second one."""
    err = re.sub(r'dyld\[\d+\]', 'dyld', q.stderr)
    return sorted(s for s in err.splitlines() if not re.match(' *(Compiling|Checking|Finished|warning: build failed|error: could not compile)', s))


def notices(q):
    return sum(s.startswith('kiri:') for s in q.stderr.splitlines())


def objects(d):
    return {p.stat().st_ino for p in d.rglob('*.o')}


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
    # A compiled proxy next to a toolchain that it does not start, as rustup's can be.
    fake, flag = c.root / 'fake', c.root / 'flag'
    flag.unlink()
    (fake / 'lib/rustlib').mkdir(parents=True)
    (fake / 'bin').mkdir()
    write(c.root / 'proxy.c', f"""#include <string.h>
#include <unistd.h>
int main(int n, char **a) {{
    char *b[n + 3];
    memcpy(b, a, n * sizeof *a);
    if (!access({json.dumps(str(flag))}, F_OK)) {{b[n++] = "--cfg"; b[n++] = "control";}}
    b[n] = 0;
    return execv({json.dumps(str(sdk / 'rustc'))}, b);
}}
""")
    subprocess.run(['cc', '-o', fake / 'bin/rustc', c.root / 'proxy.c'], check=True)
    c.stock['RUSTC'] = str(fake / 'bin/rustc')
    time.sleep(2)  # Until then an answer is not remembered.
    stale('proxy with another default', lambda: flag.write_text(''))
    c.stock['RUSTC'] = str(real)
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
        blob = c.leaf / 'blob'
        blob.write_text(before)
        lib.write_text(text + f'core::arch::global_asm!(".pushsection {RODATA}", "{word} \\"{blob}\\"", ".popsection");\n')
        stale(word, lambda: blob.write_text(after))
        c.run({})
        assert 'unit' in c.phase('library_hit')
    # Paths from where rustc runs, outside the package. One file names another.
    blob, listed = c.ws / 'assets/blob', c.ws / 'assets/list.s'
    write(blob, 'A')
    write(listed, '.incbin "assets/blob"\n')
    lib.write_text(text + 'core::arch::global_asm!(".pushsection ' + RODATA + '", ".include \\"assets/list.s\\"", ".popsection");\n')
    stale('a file that an included file names', lambda: blob.write_text('B'))
    stale('an included file outside the package', lambda: listed.write_text('.incbin "assets/blob"\n.byte 1\n'))
    c.run({})
    assert 'unit' in c.phase('library_hit')
    blob = c.leaf / 'blob'
    # A file its build script made. The script itself does not change.
    made = c.root / 'made'
    made.write_text('A')
    script_file = c.leaf / 'build.rs'
    script_file.write_text(f'fn main() {{let made = {json.dumps(str(made))}; println!("cargo::rerun-if-changed={{made}}"); std::fs::copy(made, std::env::var("OUT_DIR").unwrap() + "/blob").unwrap();}}\n')
    lib.write_text(text + 'core::arch::global_asm!(".pushsection ' + RODATA + '", concat!(".incbin \\"", env!("OUT_DIR"), "/blob\\""), ".popsection");\n')
    stale('.incbin of OUT_DIR', lambda: made.write_text('B'))
    c.run({})
    assert 'unit' in c.phase('library_hit')
    script_file.unlink()
    # Only the word, and a file next to it that nothing reads.
    lib.write_text(text + '// .incbin\n')
    c.run({})
    c.run({})
    assert {'unit', 'shape'} <= c.phase('library_hit')
    lib.write_text(text)
    blob.unlink()

    # rustc finds the library `sub/x` as DIR/libsub/x.a.
    def archive(n):
        d = c.root / 'native/libsub'
        write(d / 'c.c', f'int control_c(void) {{return {n};}}\n')
        subprocess.run(['cc', '-c', 'c.c', '-o', 'c.o'], cwd=d, check=True)
        static_library('controlc.a', 'c.o', cwd=d)
    archive(7)
    lib.write_text(text + '#[link(name="sub/controlc", kind="static")] extern "C" { pub fn control_c()->i32; }\n')
    c.stock['RUSTFLAGS'] = f'-L native={c.root}/native'
    stale('static library in a subdirectory', lambda: archive(8))
    c.run({})
    assert 'unit' in c.phase('library_hit')
    del c.stock['RUSTFLAGS']
    lib.write_text(text)

    # An edit of a large file that keeps its size and its modification time.
    blob = c.root / 'large'
    blob.write_bytes(b'A' * 100_000)
    old = blob.stat()

    def edit():
        with open(blob, 'r+b') as f:
            f.write(b'B')
        os.utime(blob, ns=(old.st_atime_ns, old.st_mtime_ns))
    lib.write_text(text + f'pub static LARGE: &[u8] = include_bytes!("{blob}");\n')
    c.run({})
    time.sleep(2)  # Until then a digest of the file is not remembered.
    stale('same size and modification time', edit)
    lib.write_text(text)

    # An edit between the end of the compile and the digest of its sources.
    end = 'os.execv(RUSTC, [RUSTC, *a])'.replace('RUSTC', repr(str(sdk / 'rustc')))
    new = str(c.root / 'new')
    hook = f"""if a[a.index('--crate-name') + 1:][:1] == [{c.n['leaf']!r}] and os.path.exists({new!r}):
    import subprocess
    rc = subprocess.run([{str(sdk / 'rustc')!r}, *a]).returncode
    os.rename({new!r}, {str(part)!r})
    sys.exit(rc)
"""
    assert end in script
    real.write_text(script.replace(end, hook.replace("if a[", "if '--crate-name' in a and a[") + end))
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
            # Until none is left: one that has just started or is still ending can write.
            while left := running((f'HOME={c.root}',)):
                for pid in left:
                    with contextlib.suppress(ProcessLookupError):
                        os.kill(pid, signal.SIGKILL)
                q.poll()
            q.wait()
            rows = [json.loads(s) for s in events.read_text().splitlines()]
            cut += not any(e['phase'] == 'library_published' and e['crate'] == c.n['leaf'] for e in rows)
            c.run({})
            assert c.libraries() == stock, 'wrong restore: interrupted writer'
        assert cut, 'no writer was interrupted'
        lib.write_text(text)
        part.write_text(source)

    # A harness that includes a file of its package through the assembler.
    lib, blob = c.app / 'src/lib.rs', c.app / 'blob'
    blob.write_text('A')
    lib.write_text('core::arch::global_asm!(".pushsection ' + RODATA + '", ".globl ' + C + 'control_blob", "' + C + 'control_blob: .IncBin \\"%s\\"", ".popsection");\nextern "C" { static control_blob: u8; }\n#[test] fn blob() {assert_eq!(unsafe{control_blob}, b\'A\');}\n' % blob + lib.read_text())
    c.run({})
    assert 'blob ... ok' in c.run({}, again=True).stdout and c.harnesses() == 0
    blob.write_text('B')
    assert 'blob ... FAILED' in c.run({}, 101, again=True).stdout, 'stale harness'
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
            c.edit(c.ws / 'vendor/one/src/lib.rs', 'pub fn', f'// {unit} {sig}\npub fn')
    # The command reaches the program byte for byte, also when it is not UTF-8.
    q = subprocess.run([worker, '/usr/bin/printf', '%s', b'raw\xff'], capture_output=True, env=dict(os.environ, **c.on))
    assert (q.returncode, q.stdout) == (0, b'raw\xff'), q
    print(f'{c.root.name}: passed')


def places(ws, n):
    """Libraries from git, a vendored registry, a patch, and a path outside the workspace."""
    def crate(d, name, value, extra=''):
        write(d / 'Cargo.toml', f'[package]\nname="{name}"\nversion="1.0.0"\nedition="2021"\n{extra}')
        write(d / 'src/lib.rs', f'pub fn number()->i32 {{{value}}}\n')
    at = ws.parent
    write(at / 'repo/Cargo.toml', '[workspace]\nmembers=["git", "mac"]\n')
    crate(at / 'repo/git', 'git', 'mac::one!()', '[dependencies]\nmac={path="../mac"}\n')
    crate(at / 'repo/mac', 'mac', 1, '[lib]\nproc-macro=true\n')
    write(at / 'repo/mac/src/lib.rs', 'use proc_macro::TokenStream;\n#[proc_macro] pub fn one(_: TokenStream)->TokenStream {"1".parse().unwrap()}\n')
    for a in (['init', '-q'], ['add', '.'], ['-c', 'user.name=control', '-c', 'user.email=control@example.invalid', 'commit', '-qm', 'control']):
        subprocess.run(['git', *a], cwd=at / 'repo', check=True)
    for name, value in (('vendored', 10), ('patched', 0)):
        crate(at / 'vendor' / name, name, value)
        write(at / 'vendor' / name / '.cargo-checksum.json', json.dumps(dict(files={}, package='0' * 64)))
    crate(at / 'patch', 'patched', 100)
    crate(at / 'outside', 'outside', 1000)
    write(ws / '.cargo/config.toml', f'[source.crates-io]\nreplace-with="vendor"\n[source.vendor]\ndirectory="{at}/vendor"\n[net]\noffline=false\n')
    crate(ws, n['app'], 'git::number() + vendored::number() + patched::number() + outside::number()',
          f'[workspace]\n[dependencies]\ngit={{git="file://{at}/repo"}}\nvendored="1"\npatched="1"\noutside={{path="../outside"}}\n'
          '[patch.crates-io]\npatched={path="../patch"}\n')
    write(ws / 'src/lib.rs', (ws / 'src/lib.rs').read_text() + '#[test] fn verdict() {assert_eq!(number(), 1111);}\n')
    write(at / 'home/config.toml', '')
    subprocess.run([sdk / 'cargo', 'fetch'], cwd=ws, check=True, capture_output=True,
                   env=dict(PATH=f'{sdk}:/usr/bin:/bin', HOME=str(at), CARGO_HOME=str(at / 'home'), RUSTC=str(sdk / 'rustc')))


def sources():
    """Where a dependency comes from does not matter, nor does a store that lost files or is full."""
    c = Case('sources', places, dict(app='report', middle='', leaf=''), f'file://{top}/sources')
    libs = {'git', 'mac', 'vendored', 'patched', 'outside'}
    c.run()
    stock = c.libraries()
    c.run({})
    assert c.libraries() == stock and c.phase('library_published') >= libs, c.events
    c.run({})
    assert c.libraries() == stock and c.phase('library_hit') >= libs, c.events
    for path in ('patch', 'outside'):
        c.edit(c.root / path / 'src/lib.rs', '{1', '{2')
        c.run({}, 101)
        assert path.replace('patch', 'patched') not in c.phase('library_hit') and 'vendored' in c.phase('library_hit')
        c.edit(c.root / path / 'src/lib.rs', '{2', '{1')

    # Something cleaned the store and left the entries that lead to its files.
    for keep in (0, 1):
        for i, p in enumerate(sorted((top / 'sources/objects').iterdir())):
            if not keep or i % 2:
                p.unlink()
        c.run({})
        assert c.libraries() == stock
        c.run({})
        assert c.libraries() == stock and c.phase('library_hit') >= libs, 'the store was not repaired'

    full = c.root / 'full'
    full.mkdir()
    shutil.rmtree(c.target)
    env = {**c.stock, **c.on, 'CONTROL_LOG': os.devnull, 'KIRI_STORE_URL': f'file://{full}'}
    way, command = ['unshare', '-rm'], [str(sdk / 'cargo'), 'test', '--offline', '--locked']
    if MAC:
        image = c.root / 'full.dmg'
        subprocess.run(['hdiutil', 'create', '-quiet', '-size', '1m', '-fs', 'HFS+', '-volname', 'control', image], check=True)
        subprocess.run(['hdiutil', 'attach', '-quiet', '-nobrowse', '-mountpoint', full, image], check=True)
        with open(full / 'filler', 'wb', buffering=0) as f:
            try:
                while f.write(b'x' * 4096):
                    pass
            except OSError:
                pass
        way = []
    elif not shutil.which(way[0]) or subprocess.run([*way, 'true'], capture_output=True).returncode:
        print('full disk: not tested, needs a mount namespace')
        way = None
    else:
        way += ['sh', '-ec', 'mount -t tmpfs -o size=64k,mode=700 none "$0"; exec "$@"', str(full)]
    if way is not None:
        q = subprocess.run([*way, *command], cwd=c.ws, env=env, capture_output=True, text=True)
        if MAC:
            # Something else on the machine may still look at the new volume.
            until = time.monotonic() + 10
            while (done := subprocess.run(['hdiutil', 'detach', '-quiet', '-force', full])).returncode and time.monotonic() < until:
                time.sleep(.5)
            done.check_returncode()
        assert q.returncode == 0 and 'verdict ... ok' in q.stdout and c.libraries() == stock, q.stderr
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
    write(ws / 'uses/build.rs', 'fn main() {println!("cargo::rerun-if-changed=data\\ncargo:rerun-if-changed=../declared.txt\\ncargo::rerun-if-changed=../declared\\ncargo::rerun-if-changed=../script.txt\\ncargo::rerun-if-env-changed=DECLARED\\ncargo::rustc-env=FROM_SCRIPT={}", std::fs::read_to_string("../script.txt").unwrap())}\n')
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
    write(ws / 'app/src/lib.rs', '#[test] fn shows() {assert!(!top::facts().is_empty());}\n' + TURN)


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


def dynamic(ws, n):
    """low (exports a macro with an assembler include) -> dyn (a dynamic library) -> top -> app"""
    write(ws / 'Cargo.toml', '[workspace]\nresolver="2"\nmembers=["*"]\nexclude=["target"]\n' + PROFILE)
    package(ws / 'low', 'low')
    write(ws / 'low/src/lib.rs', """#[macro_export] macro_rules! blob {() => {
    core::arch::global_asm!(".pushsection SECTION", concat!(".incbin \\"", env!("OUT_DIR"), "/blob\\""), ".popsection");
}}
""".replace('SECTION', RODATA))
    package(ws / 'dy', 'dy', [('low', '../low')], '[lib]\ncrate-type=["dylib"]')
    write(ws / 'dy/src/lib.rs', 'pub use low::blob;\n')
    # Neither the package nor what its script declares shows which file the script makes.
    package(ws / 'made', 'made')
    write(ws / 'made/src/lib.rs', 'pub const MADE: &str = "A";\n')
    package(ws / 'top', 'top', [('dy', '../dy')], 'build="build.rs"\n[build-dependencies]\nmade={path="../made"}')
    write(ws / 'top/build.rs', 'fn main() {println!("cargo::rerun-if-changed=build.rs"); std::fs::write(std::env::var("OUT_DIR").unwrap() + "/blob", made::MADE).unwrap();}\n')
    write(ws / 'top/src/lib.rs', 'dy::blob!();\npub fn one()->i32 {1}\n')
    package(ws / 'app', 'app', [('top', '../top')])
    write(ws / 'app/src/lib.rs', '#[test] fn runs() {assert_eq!(top::one(), 1);}\n' + TURN)


def below_dynamic(shared):
    """What a crate below a dynamic library exports counts above it."""
    c = Case('dynamic-' + shared.split(':')[0], dynamic, dict(app='app', leaf='low'), shared)
    c.run({})
    c.run({})
    assert 'top' in c.phase('library_hit')
    c.edit(c.ws / 'made/src/lib.rs', '"A"', '"B"')
    c.run()
    stock = c.libraries()
    c.run({})
    assert c.libraries() == stock, 'wrong restore: assembler include below a dynamic library'
    print(f'{c.root.name}: passed')


def same(c, what, hits=(), misses=(), args=None):
    """The worker gives what plain Cargo gives: status, libraries and messages."""
    want = c.run(rc=None, args=args)
    stock = c.libraries()
    got = c.run({}, rc=None, args=args)
    mine = c.libraries()
    other = {p: (stock.get(p), mine.get(p)) for p in stock.keys() | mine.keys() if stock.get(p) != mine.get(p)}
    assert (got.returncode, other) == (want.returncode, {}), ('wrong restore: ' + what, got.returncode, want.returncode, other)
    # Cargo counts a message for one unit and its duplicate for the other, by who ends first.
    a, b = ([s for s in text(q) if not re.search(r'generated \d+ (warning|error)|\(\d+ duplicate', s)] for q in (got, want))
    assert a == b, (what, got.stderr, want.stderr)
    found = c.phase('library_hit')
    assert found >= set(hits) and not found & set(misses), (what, found, [(e['crate'], e['reason']) for e in c.events if 'reason' in e])


DLLTOOL = """#!/bin/sh
# Stands for the program with which rustc makes import libraries for Windows.
while [ "$1" != -l ]; do shift; done
d=$(mktemp -d); echo VERSION > "$d/import.o"; rm -f "$2"; /usr/bin/ar rcD "$2" "$d/import.o"; rm -r "$d"
"""


def import_library(c, target, args):
    """What such a program makes becomes part of a library."""
    lib, tool = c.ws / 'top/src/lib.rs', c.root / 'bin' / (target.split('-')[0] + '-w64-mingw32-dlltool')
    before, path = lib.read_text(), c.stock['PATH']
    lib.write_text(before + '#[link(name="kernel32", kind="raw-dylib")] extern "system" { fn GetTickCount() -> u32; }\n'
                   'pub fn ticks() -> u32 { unsafe { GetTickCount() } }\n')
    c.stock['PATH'] = f'{tool.parent}:{path}'
    for version in 'one', 'two':
        write(tool, DLLTOOL.replace('VERSION', version))
        tool.chmod(0o755)
        same(c, f'import library {version}', misses={'top'}, args=args)
        same(c, f'import library {version} again', hits={'top'}, args=args)
    lib.write_text(before)
    c.stock['PATH'] = path


def target_controls(shared):
    """Release builds with --target naming the host."""
    c = Case('target-' + shared.split(':')[0], facts, dict(app='app', leaf='uses'), shared)
    c.cmd, c.steady = 'build', True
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
    others = [p.parent.name for p in (sdk.parent / 'lib/rustlib').glob('*/lib') if p.parent.name != host]
    for i, other in enumerate(others):
        # Checks and libraries need no linker. What runs on the host is there already.
        for command, options in (('check', []), ('clippy', []), ('build', ['--lib']), ('build', ['--release', '--lib'])):
            c.cmd, args = command, [*options, '--workspace', '--target', other]
            same(c, f'first {command} for {other}', misses={'uses', 'top'}, args=args)
            same(c, f'second {command} for {other}', hits={'fact', 'uses', 'top', 'app'}, args=args)
            assert not c.phase('library_local'), c.events
        c.edit(c.ws / 'fact/src/lib.rs', '{2}', f'{{{i + 3}}}')
        same(c, 'edit for ' + other, misses={'fact', 'uses', 'top'}, args=args)
        c.edit(c.ws / 'fact/src/lib.rs', f'{{{i + 3}}}', '{2}')
        if other.endswith('-windows-gnu') and shutil.which('ar'):
            import_library(c, other, args)
    print(f'{c.root.name}: passed, other targets: {others}')


def check_controls(shared):
    """cargo check and Clippy: metadata and every message."""
    c = Case('check-' + shared.split(':')[0], facts, dict(app='app', leaf='uses'), shared)
    c.steady = True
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
        # Otherwise what Cargo has begun when the first one fails is a matter of time.
        all = [*args, '--keep-going']
        for _ in range(2):
            same(c, 'denied lint', misses={'uses'}, args=all)
            assert c.run({}, 101, args=all).returncode == 101
        lints('')
        write(ws / f'app/tests/{c.cmd}.txt', '')
        # The tests and the binary of that package are compiled again, its library is not.
        same(c, 'file next to the tests', hits={'uses', 'top', 'app'}, args=args)
        # `kiri` looks into its own store first, which starts empty.
        missed = {e['crate'] for e in c.events if e.get('phase') == 'library_miss' and e['tier'] == 'shared'}
        assert missed == {'reads', 'app'}, missed
        step('edit', lambda: c.edit(lib, 'return 1', 'return 11'))
    step('clippy.toml', lambda: conf.write_text('too-many-arguments-threshold=2\n'))
    assert 'too many arguments' in c.run({}, args=args).stderr
    step('changed clippy.toml', lambda: conf.write_text('too-many-arguments-threshold=9\n'))
    step('nearer clippy.toml', lambda: write(ws / 'uses/.clippy.toml', 'too-many-arguments-threshold=1\n'))
    write(c.root / 'conf/clippy.toml', 'too-many-arguments-threshold=8\n')
    step('CLIPPY_CONF_DIR', lambda: c.stock.update(CLIPPY_CONF_DIR=str(c.root / 'conf')))
    # Clippy looks above the real folder of a package that is reached through a link.
    real = c.root / 'real/linked'
    package(real, 'linked')
    write(real / 'src/lib.rs', 'pub fn many(_: i32, _: i32, _: i32) {}\n')
    (ws / 'linked').symlink_to(real)
    subprocess.run([sdk / 'cargo', 'generate-lockfile', '--offline'], cwd=ws, env=c.stock, check=True, capture_output=True)
    del c.stock['CLIPPY_CONF_DIR']
    same(c, 'linked package', args=args)
    same(c, 'linked package', hits={'linked'}, args=args)
    write(c.root / 'real/clippy.toml', 'too-many-arguments-threshold=2\n')
    same(c, 'clippy.toml above the real folder', misses={'linked'}, args=args)
    step('Clippy arguments', a=[*args, '--', '-Aclippy::needless_return'])
    step('other Clippy arguments', a=[*args, '--', '-Wclippy::missing_const_for_fn'])
    # A package is the same whether the build names it or needs it for another one, unless
    # Clippy leaves out those that are not named.
    one = ['-p', 'app', '--all-targets']
    same(c, 'every package', args=args)
    same(c, 'one package', hits={'uses'}, args=one)
    same(c, 'every package, --no-deps', args=[*args, '--no-deps'])
    same(c, 'one package, --no-deps', misses={'uses'}, args=[*one, '--no-deps'])
    # Another lint driver may read files that Kiri does not know of.
    lints = c.root / 'lints'
    lints.write_text('#!/bin/sh\nexec "$@"\n')
    lints.chmod(0o755)
    c.cmd = 'check'
    c.stock['RUSTC_WORKSPACE_WRAPPER'] = str(lints)
    for _ in range(2):
        same(c, 'another workspace wrapper', misses=every, args=args)
    del c.stock['RUSTC_WORKSPACE_WRAPPER']
    c.cmd = 'clippy'
    # These lints look at the manifests of all packages.
    more = [*args, '--', '-Wclippy::cargo']
    for _ in range(2):
        same(c, 'package lints', misses=every, args=more)
    print(f'{c.root.name}: passed')


def watched(shared):
    """Another wrapper starts the worker for each compile, and RUSTC is not set."""
    c = Case('watched-' + shared.split(':')[0], single, dict(app='report', middle='shape', leaf='unit'), shared)
    libs, watcher = {'unit', 'shape'}, c.root / 'watcher'
    watcher.write_text(f'''#!/usr/bin/python3 -I
import subprocess, sys
sys.exit(subprocess.run([{str(worker)!r}, *sys.argv[1:]], close_fds=False).returncode)
''')
    watcher.chmod(0o755)
    direct = dict(c.stock, RUSTC=str(sdk / 'rustc')), c.on
    behind = {k: v for k, v in c.stock.items() if k != 'RUSTC'}, dict(c.on, RUSTC_WRAPPER=str(watcher))
    for turn, jobs in enumerate(((direct, behind), (behind, direct))):
        (c.leaf / 'src/part.rs').write_text(f'pub const PART: i32 = 42 + {turn} * 0;\n')
        c.stock, c.on = jobs[0]
        c.run()
        stock = c.libraries()
        c.run({})
        assert c.phase('library_published') >= libs and not c.phase('library_hit') & libs and c.libraries() == stock
        c.stock, c.on = jobs[1]
        c.run({})
        assert c.phase('library_hit') >= libs and c.libraries() == stock, c.events
    # One unit at a time: only the first may wait for a store that does not answer.
    # In CI there is no local store beside a shared one.
    c.stock, c.on = behind
    with socket.socket(socket.AF_UNIX) as silent:
        silent.bind(str(c.root / 'silent'))
        silent.listen(64)
        q = c.run(dict(KIRI_STORE_URL=f'reapi+unix://{c.root}/silent', CARGO_BUILD_JOBS='1', CI='true'))
    waits = [e for e in c.events if e.get('phase') == 'library_store_error']
    assert notices(q) == 1 and len(waits) == 1, (q.stderr, waits)
    # The others are compiled as usual, and the events say that they were not stored.
    assert c.phase('library_local') >= libs and not c.phase('library_published'), c.events
    print(f'{c.root.name}: passed')


def chain(ws, n):
    """low -> mid -> high -> app, with enough code in each to measure."""
    write(ws / 'Cargo.toml', '[workspace]\nresolver="2"\nmembers=["*"]\nexclude=["target"]\n')
    below = None
    for name in ('low', 'mid', 'high', 'app'):
        package(ws / name, name, [(below, f'../{below}')] if below else [])
        call = f'{below}::total(x) + {below}::generic(&[x])' if below else 'edited::VALUE + include_str!("text.txt").len() as u64'
        body = ''.join(f"""pub mod m{i} {{
    use std::collections::BTreeMap;
    #[derive(Clone, Debug, PartialEq, PartialOrd)] pub struct S {{pub a: u64, pub b: String, pub c: Vec<Option<u32>>}}
    pub fn run(x: u64)->u64 {{let mut m = BTreeMap::new(); for k in 0..x % 7 + 2 {{m.insert(format!("{{k}}-{i}"), S {{a: k, b: k.to_string(), c: vec![None, Some({i})]}});}}
        let mut v: Vec<_> = m.values().cloned().collect(); v.sort_by(|p, q| q.partial_cmp(p).unwrap()); v.iter().map(|s| s.a + format!("{{s:?}}").len() as u64).sum()}}
}}
""" for i in range(8))
        # So that a change of one file is a small one.
        for i in range(4):
            write(ws / name / f'src/part{i}.rs', '')
        write(ws / name / 'src/lib.rs', ('mod edited;\n' if not below else '') + ''.join(f'mod part{i};\n' for i in range(4)) + body
              + f'pub fn small(x: u64)->u64 {{x ^ 1}}\npub fn generic<T: Copy + Into<u64>>(v: &[T])->u64 {{v.iter().map(|x| small((*x).into())).sum()}}\nfn unused_{name}() {{}}\n'
              + f'pub fn total(x: u64)->u64 {{{call} + ' + ' + '.join(f'm{i}::run(x)' for i in range(8)) + '}\n')
        below = name
    write(ws / 'low/src/edited.rs', 'pub const VALUE: u64 = 1;\npub fn odd(x: u64)->u64 {x * 3}\n')
    write(ws / 'low/src/text.txt', 'text')
    with open(ws / 'app/src/lib.rs', 'a') as f:
        f.write('#[test] fn verdict() {println!("total {}", total(3));}\n')


def incremental(shared):
    """Cargo asks for incremental compiles, as it does by default. A kept target works as with plain Cargo."""
    c = Case('incremental-' + shared.split(':')[0], chain, dict(app='app', leaf='low'), shared)
    write(c.root / 'home/config.toml', '')
    libs, edited, middle = {'low', 'mid', 'high', 'app'}, c.ws / 'low/src/edited.rs', c.ws / 'mid/src/lib.rs'
    show, state = ['-p', 'app', '--', '--nocapture'], c.target / 'debug/incremental'
    good, above = edited.read_text(), middle.read_text()

    def commands():
        """What rustc was asked, without the request for the linker's list of inputs."""
        return sorted([x for x in a if 'dependency-file' not in x and '-dependency_info' not in x] for a in c.argv)

    def both(what, rc=0, restored=False, fresh=False):
        """The same build on the target that plain Cargo keeps and on the one the worker keeps."""
        c.use('empty-cargo' if fresh else 'cargo')
        want = c.run(rc=rc, keep=True, args=show)
        argv, stock = commands(), c.contents()
        c.use('empty-kiri' if fresh else 'kiri')
        before = objects(state)
        got = c.run({}, rc, keep=True, args=show)
        assert re.findall('^total .*', got.stdout, re.M) == re.findall('^total .*', want.stdout, re.M), what
        assert not notices(got), got.stderr
        if restored:
            assert not c.compiled(False) and objects(state) == before, (what, c.compiled(False))
        else:
            assert commands() == argv, (what, 'not the commands of plain Cargo')
            assert rc or c.contents() == stock, (what, 'not what plain Cargo builds')
        return len(before & objects(state))

    both('first build')
    assert c.phase('library_published') >= libs, c.events
    both('nothing changed')
    assert not c.argv
    for value in '23':
        edited.write_text(good.replace('1', value))
        reused = both('edit')
        assert set(c.compiled(False)) == libs and reused > 10, reused
    # A new checkout of the same source: Cargo asks for everything, and all of it is restored.
    for p in c.ws.rglob('*'):
        if p.is_file() and c.target not in p.parents:
            os.utime(p)
    both('new file times', restored=True)
    assert not c.argv and c.phase('library_hit') >= libs, c.argv
    edited.write_text(good.replace('1', '7'))
    assert both('edit after new file times') > 10 and set(c.compiled(False)) == libs
    middle.write_text(above.replace('x ^ 1', 'x ^ 2'))
    assert both('edit in the middle') > 10 and 'low' not in c.compiled(False)
    # Restored: nothing is compiled, and the state stays that of an older source.
    middle.write_text(above)
    edited.write_text(good)
    both('reverted edits', restored=True)
    assert not c.argv and c.phase('library_hit') >= libs
    for value in '45':
        edited.write_text(good.replace('1', value))
        c.use('kiri')
        before = objects(state)
        c.run({}, keep=True, args=show)
        got = re.findall('^total .*', c.run({}, keep=True, args=show).stdout, re.M)
        assert len(before & objects(state)) > 10
        c.use(None)
        assert got == re.findall('^total .*', c.run(args=show).stdout, re.M), 'edit on older state'
    edited.write_text(good + 'pub fn broken()->i32 {"text"}\n')
    both('compiler error', 101)

    # Another machine with an empty target, for tests too, and an edit there.
    edited.write_text(good)
    both('empty target', restored=True, fresh=True)
    assert not c.harnesses() and c.phase('library_hit') >= libs
    edited.write_text(good.replace('1', '6'))
    c.use(None)
    c.run(args=show)
    stock, argv = c.contents(), commands()
    c.run({}, args=show)
    assert c.contents() == stock and commands() == argv, 'edit with an empty target'

    # Builds that are not incremental have their own results.
    for value in '01':
        c.stock['CARGO_INCREMENTAL'] = value
        c.run(args=show)
        stock = c.contents()
        c.run({}, args=show)
        assert c.contents() == stock
        assert c.phase('library_published' if value == '0' else 'library_hit') >= libs, (value, c.events)
    del c.stock['CARGO_INCREMENTAL']

    # Killed compiles.
    cut, log = 0, c.root / 'killed.rustc'
    for turn in range(8):
        edited.write_text(good.replace('1', str(turn + 10)))
        c.use('kiri')
        log.write_text('')
        q = subprocess.Popen([sdk / 'cargo', 'test', '--offline', '-p', 'app'], cwd=c.ws, env=dict(c.stock, **c.on, CONTROL_LOG=str(log)),
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
        while q.poll() is None and f'"--crate-name", "{("low", "mid", "high", "app")[turn % 4]}"' not in log.read_text():
            time.sleep(0.002)
        time.sleep((0, 0.1)[turn // 4])
        if q.poll() is None:
            os.killpg(q.pid, signal.SIGKILL)
            cut += 1
        q.wait()
        got = re.findall('^total .*', c.run({}, keep=True, args=show).stdout, re.M)
        c.use(None)
        assert got == re.findall('^total .*', c.run(args=show).stdout, re.M), 'killed compile'
    assert cut > 3, cut

    # rustc does not see that a file changed which only the assembler reads, so such a library
    # is only stored if it is not incremental.
    blob = c.root / 'blob'
    edited.write_text('core::arch::global_asm!(".pushsection ' + RODATA + '", ".globl ' + C + 'control_blob", "' + C + 'control_blob: .incbin \\"%s\\"", ".popsection");\nextern "C" { static control_blob: u8; }\npub const VALUE: u64 = 1;\npub fn odd(x: u64)->u64 {x + unsafe{control_blob} as u64}\n' % blob)
    for content in 'AB':
        blob.write_text(content)
        c.run({}, args=show)
        assert not c.phase('library_published') & {'low'} and 'low' in c.compiled(False)
    c.use('kiri')
    for content in 'CD':
        blob.write_text(content)
        edited.write_text(edited.read_text() + f'pub const {content}: u8 = 0;\n')
        c.run({}, keep=True, args=show)
    c.use(None)
    want = re.findall('^total .*', c.run(args=show).stdout, re.M)
    assert re.findall('^total .*', c.run({}, args=show).stdout, re.M) == want, 'reused code in the store'
    c.stock['CARGO_INCREMENTAL'] = '0'
    for content in 'EF':
        blob.write_text(content)
        want = re.findall('^total .*', c.run(args=show).stdout, re.M)
        for again in (False, True):
            got = re.findall('^total .*', c.run({}, args=show).stdout, re.M)
            assert got == want and ('low' in c.compiled(False)) != again, (content, again, c.compiled(False))
    print(f'{c.root.name}: passed; {reused} objects reused after an edit, {c.count} cargo runs')


def picks(ws, n):
    """Every test leaves a file, so that a verdict without a run shows."""
    package(ws, n['app'], extra='build="build.rs"\n[features]\nalternate=[]\n[workspace]')
    write(ws / 'c.c', 'int control_c(void) { return 7; }\n')
    write(ws / 'build.rs', ARCHIVE)
    write(ws / 'guide.txt', 'good')
    tests = (('default_case', '#[cfg(not(feature="alternate"))]', ''), ('alternate_case', '#[cfg(feature="alternate")]', ''),
             ('debug_case', '#[cfg(debug_assertions)]', ''), ('release_case', '#[cfg(not(debug_assertions))]', ''),
             ('text', '', 'assert_eq!(include_str!("../guide.txt"), "good");'), ('native', '', 'assert_eq!(unsafe{control_c()}, 7);'))
    write(ws / 'src/lib.rs', 'extern "C" { pub fn control_c()->i32; }\n' + ''.join(
        f'{when} #[test] fn {name}() {{std::fs::write("ran/{name}", "").unwrap(); {check}}}\n' for name, when, check in tests))


def selections(shared):
    """Other features, profiles and inputs on one kept target, compared with the target that plain Cargo keeps."""
    c = Case('selections-' + shared.split(':')[0], picks, dict(app='report'), shared)
    ran, text, native = c.ws / 'ran', c.ws / 'guide.txt', c.ws / 'c.c'

    def tests(extra, args, rc, keep):
        shutil.rmtree(ran, ignore_errors=True)
        ran.mkdir()
        q = c.run(extra, rc, keep, ['-p', 'report', *args])
        said = dict(re.findall(r'^test (\S+) \.\.\. (\S+)$', q.stdout, re.M))
        assert set(said) == {p.name for p in ran.iterdir()}, (said, 'a verdict without a run')
        return said

    def check(what, args, passed, failed=()):
        want, rc = dict.fromkeys(passed, 'ok') | dict.fromkeys(failed, 'FAILED'), 101 if failed else 0
        for extra, target in ((None, 'cargo'), ({}, 'kiri'), ({}, 'empty')):
            c.use(target)
            got = tests(extra, args, rc, target != 'empty')
            assert got == want, (what, target, got)
        # The last target was empty, and the kept one had stored everything.
        assert not c.argv and c.phase('library_hit') >= {'report'}, (what, c.argv, c.events)
    plain, both = ['debug_case', 'default_case'], ['text', 'native']
    check('first build', [], plain + both)
    check('features', ['--all-features'], ['alternate_case', 'debug_case'] + both)
    check('features and release', ['--all-features', '--release'], ['alternate_case', 'release_case'] + both)
    check('back', [], plain + both)
    c.edit(text, 'good', 'oops')
    check('included file', [], plain + ['native'], ['text'])
    c.edit(text, 'oops', 'good')
    c.edit(native, '7', '8')
    check('native archive', [], plain + ['text'], ['native'])
    c.edit(native, '8', '7')
    check('reverted edits', [], plain + both)
    print(f'{c.root.name}: passed; {c.count} cargo runs')


class Chain(Case):
    """Crates that take long enough to compile for their state to be stored."""
    crates = {'low', 'mid', 'high', 'app'}
    show = ['-p', 'app', '--', '--nocapture']
    part = [f'#[derive(Clone, Debug, PartialEq)] pub struct Part{i}(pub Vec<u64>);\n' for i in range(4)]

    def __init__(self, label, shared):
        super().__init__(label, chain, dict(app='app', leaf='low'), shared)
        write(self.root / 'home/config.toml', '')
        self.edited, self.state = self.ws / 'low/src/edited.rs', self.target / 'debug/incremental'
        self.parts = [self.ws / f'low/src/part{i}.rs' for i in range(4)]
        self.good = self.edited.read_text()
        self.libs = {n: self.ws / n / 'src/lib.rs' for n in self.crates}
        self.source = {n: p.read_text() for n, p in self.libs.items()}
        self.slow(0)

    def slow(self, start, many=8):
        """State of a compile that is done in a moment would not be stored. With state, this
        work is only done again if `start` changes."""
        for n, p in self.libs.items():
            p.write_text(self.source[n] + ''.join(SLOW % (f'LONG{i}', start + i) for i in range(many)))

    def loaded_for(self, wanted):
        """On a busy machine Kiri may find that compiling a crate is as quick, but not for `low`."""
        found, why = self.phase('state_loaded'), ('a compile without state', 'takes long to answer')
        quick = {e['crate'] for e in self.events if e['phase'] == 'state_not_loaded' and any(w in e['reason'] for w in why)}
        return found <= wanted <= found | quick and wanted & {'low'} <= found

    def build(self, what, loaded, rc=0, fresh=False):
        """On an empty target: what plain Cargo says on the one it keeps, or on a fresh one, and state loaded for these crates."""
        self.use('cargo')
        want = self.run(rc=rc, keep=not fresh, args=self.show)
        self.use('kiri')
        got = self.run({}, rc, args=self.show)
        assert re.findall('^total .*', got.stdout, re.M) == re.findall('^total .*', want.stdout, re.M), what
        want, said = (re.findall('`low` .* generated .*', q.stderr) for q in (want, got))
        assert said == want, (what, said, want)
        assert not notices(got) and (loaded is None or self.loaded_for(loaded)), (what, self.events)

    def missing(self):
        """Why each compile had no state."""
        return [e['reason'] for e in self.events if e['phase'] == 'state_not_loaded']

    def low(self, phase):
        return next(((e['changed_files'], e['files']) for e in self.events if e.get('crate') == 'low' and e['phase'] == phase), None)


def states(shared):
    """A machine with an empty target goes on from the state that another one stored."""
    c = Chain('states-' + shared.split(':')[0], shared)
    edited, good, crates, show, state = c.edited, c.good, c.crates, c.show, c.state
    shim, still = c.root / 'rustc', c.root / 'still'
    shim.write_text(shim.read_text().replace('os.execv', f"""if 'low' in a and os.path.exists({str(still)!r}):
    import time
    time.sleep(float(open({str(still)!r}).read()))
os.execv"""))
    c.build('first build', set())
    assert c.phase('state_stored') == crates and c.missing() == ['no store has it'] * 5, c.events
    # The library and the test of `app` each have their own.
    stored = [e for e in c.events if e['phase'] == 'state_stored']
    assert len(stored) == 5 and all(e['bytes'] and e['compile_cpu_ms'] for e in stored), stored
    c.build('nothing changed', set())
    assert not c.argv
    if not shared.startswith('file:'):
        # The server's results are used, so their state counts as used too.
        asked, = [(e['states_asked'], e['states_whole']) for e in c.events if e['phase'] == 'session']
        assert asked == (5, 5), c.events
    for value in '23':
        edited.write_text(good.replace('1', value) + QUICK % ('EDIT', value))
        c.build('edit', crates)
        assert set(c.compiled(False)) == crates and c.harnesses() == 1
        # The library and the test of `app` each ask.
        assert sum(e['phase'] in ('state_loaded', 'state_not_loaded') for e in c.events) == 5
        # One file is a small change, so the first state is still good enough for all of these.
        near = {e['crate']: (e['changed_files'], e['files']) for e in c.events if e.get('reason') == 'a stored state is nearly as good'}
        # Each crate counts the files of those below it, also if it was done before them.
        assert all(near.get(n, (1, k)) == (1, k) for n, k in (('mid', 12), ('high', 17))), near
        assert near.get('low') == (1, 7) and not c.phase('state_stored'), c.events
        keys = {e['crate']: e['key'] for e in stored}
        assert all(e['key'] == keys['low'] for e in c.events if e.get('crate') == 'low' and e['phase'].startswith('state')), c.events
    # A compile that stands still for as long as one without state takes has no more work than before.
    still.write_text(str(max(e['compile_ms'] for e in stored) / 1000))
    edited.write_text(good.replace('1', '24') + QUICK % ('EDIT', '24'))
    c.build('a busy machine', crates)
    still.unlink()
    assert c.low('state_loaded') == c.low('state_not_stored') == (1, 7), c.events
    # Another branch has a large change, so its state is stored too. Whoever does not have that
    # change goes on from the first state, although it is older.
    for p, text in zip(c.parts, c.part):
        p.write_text(text)
    edited.write_text(good.replace('1', '21') + QUICK % ('EDIT', '21'))
    c.build('another branch', crates)
    assert c.low('state_loaded') == c.low('state_stored') == (5, 7), c.events
    edited.write_text(good.replace('1', '22') + QUICK % ('EDIT', '22'))
    c.build('the same branch', crates)
    assert c.low('state_loaded') == c.low('state_not_stored') == (1, 7), c.events
    for p in c.parts:
        p.write_text('')
    edited.write_text(good.replace('1', '23') + QUICK % ('EDIT', '23'))
    c.build('the first branch', crates)
    assert c.low('state_loaded') == c.low('state_not_stored') == (1, 7), c.events
    # Cargo's folder is left alone when it has state.
    edited.write_text(good.replace('1', '4'))
    before = objects(state)
    c.run({}, keep=True, args=show)
    assert not c.phase('state_loaded') and len(before & objects(state)) > 10
    lib = c.libs['low']
    text = lib.read_text()
    # The store may have lost it meanwhile.
    if shared.startswith('file:'):
        lost = dict(KIRI_STORE_URL=f'file://{c.root}/lost')
        # Seconds on any machine, so that Kiri never finds the state not worth storing.
        long = SLOW.replace('300_000', '2_000_000')
        (c.root / 'lost').mkdir(mode=0o700)
        edited.write_text(good.replace('1', '14') + long % ('EDIT', '14'))
        c.run(lost, keep=True, args=show)
        assert 'low' in c.phase('state_stored'), c.events
        edited.write_text(good.replace('1', '15') + long % ('EDIT', '14'))
        c.run(lost, keep=True, args=show)
        assert 'low' not in c.phase('state_stored'), c.events
        # The list alone, without the packed pieces, is of no use.
        for p in (c.root / 'lost/objects').iterdir():
            if p.suffix != '.zst':
                p.unlink()
        edited.write_text(good.replace('1', '17') + long % ('EDIT', '17'))
        c.run(lost, keep=True, args=show)
        assert 'low' in c.phase('state_stored'), c.events
    lib.write_text(text)
    # Very different sources, and a compiler error.
    lib.write_text(text.replace('pub mod m3', 'pub mod other').replace('m3::run', 'other::run').replace('k.to_string()', 'String::new()'))
    c.build('another version', crates)
    lib.write_text(text)
    edited.write_text(good + 'pub fn broken()->i32 {"text"}\n')
    c.build('compiler error', {'low'}, 101)
    # rustc does not see that a file changed which only the assembler reads, and would go on
    # with the old object. The state of such a compile is not stored.
    blob = c.root / 'blob'
    edited.write_text('core::arch::global_asm!(".pushsection ' + RODATA + '", ".globl ' + C + 'control_blob", "' + C + 'control_blob: .incbin \\"%s\\"", ".popsection");\nextern "C" { static control_blob: u8; }\npub const VALUE: u64 = 1;\npub fn odd(x: u64)->u64 {x + unsafe{control_blob} as u64}\n#[inline(never)] pub fn blob()->u64 {(unsafe{control_blob}) as u64}\n' % blob)
    above = lib.read_text()
    lib.write_text(above.replace('edited::VALUE +', 'edited::blob() +'))
    for content in 'ABA':
        blob.write_text(content)
        c.build('assembler include', None, fresh=True)
        assert 'low' in c.phase('state_loaded') and 'low' not in c.phase('state_stored'), c.events
    lib.write_text(above)
    # Without incremental compiles there is no state.
    edited.write_text(good.replace('1', '7'))
    c.run(dict(CARGO_INCREMENTAL='0'), args=show)
    assert not any(e['phase'].startswith('state') for e in c.events)
    print(f'{c.root.name}: passed; {c.count} cargo runs')


def states_damaged(shared):
    """State that is damaged in the store: compiled without."""
    c = Chain('states-damaged', shared)
    edited, good, crates, show = c.edited, c.good, c.crates, c.show
    store = c.root / 'damaged'
    store.mkdir(mode=0o700)
    edited.write_text(good.replace('1', '5'))
    c.run(dict(KIRI_STORE_URL=f'file://{store}'), args=show)
    for p in (store / 'objects').iterdir():
        p.write_bytes(p.read_bytes()[:-9] + bytes(9))
    edited.write_text(good.replace('1', '6'))
    want = c.run(args=show)
    got = c.run(dict(KIRI_STORE_URL=f'file://{store}'), args=show)
    assert re.findall('^total .*', got.stdout, re.M) == re.findall('^total .*', want.stdout, re.M)
    assert not c.phase('state_loaded') and set(c.compiled(False)) == crates
    # That stored it again. Without the packed pieces the list alone is of no use.
    for p in (store / 'objects').iterdir():
        if p.suffix != '.zst':
            p.unlink()
    edited.write_text(good.replace('1', '16'))
    c.run(dict(KIRI_STORE_URL=f'file://{store}'), args=show)
    assert not c.phase('state_loaded') and c.phase('state_stored') == crates, c.events
    assert c.missing() == ['part of it is gone'] * 5, c.events
    print(f'{c.root.name}: passed; {c.count} cargo runs')


def states_crash(shared):
    """The compiler crashes over the state from the store, before or after it told Cargo that
    the metadata is ready. Without that state it works, and the store gets a new one."""
    c = Chain('states-crash-' + shared.split(':')[0], shared)
    edited, good, crates, show, state = c.edited, c.good, c.crates, c.show, c.state
    # Cargo gets this warning once, also if it came before the crash.
    good += 'fn unused() {}\n'
    shim, crash = c.root / 'rustc', c.root / 'crash'
    shim.write_text(shim.read_text().replace('os.execv', CRASH.replace('RUSTC', repr(str(sdk / 'rustc'))) + 'os.execv'))
    edited.write_text(good)
    c.build('another compiler', set())
    for value, when in ('8', 'early'), ('9', 'late'):
        edited.write_text(good.replace('1', value))
        crash.write_text(when)
        c.build(when, crates, fresh=True)
        assert c.phase('library_crash') == {'low'} and 'low' in c.phase('state_stored'), c.events
        crash.unlink()
        edited.write_text(good.replace('1', value + '0'))
        c.build('after a crash', crates)
        assert not c.phase('library_crash')
    # Of two states that are as near, the one that made it crash goes, not the other.
    edited.write_text(good.replace('1', '9'))
    # The constant is in a file that changes anyway.
    c.parts[0].write_text(c.part[0] + SLOW % ('EDIT', '9'))
    c.parts[1].write_text(c.part[1])
    c.build('two states', crates)
    assert c.low('state_stored') == (2, 7), c.events
    # The newest: rustc 1.94 keeps the one before it too. The names begin with the time.
    session = max(state.glob('low-*/s-*-*-*'), key=lambda p: p.name)
    crash.write_text('early ' + session.name)
    c.parts[1].write_text('')
    c.build('between them', crates)
    assert c.phase('library_crash') == {'low'} and c.low('state_loaded') == c.low('state_stored') == (1, 7), c.events
    c.parts[0].write_text('')
    c.parts[1].write_text(c.part[1])
    c.build('between them again', crates)
    assert not c.phase('library_crash') and c.low('state_loaded') == (1, 7), c.events
    c.parts[1].write_text('')
    # Over state of its own it crashes as with plain Cargo.
    crash.write_text('early')
    edited.write_text(good.replace('1', '11'))
    c.run({}, 101, keep=True, args=show)
    assert not c.phase('library_crash')
    print(f'{c.root.name}: passed; {c.count} cargo runs')


def states_check(shared):
    """Checking has state of its own. A warning in code that did not change comes from it."""
    c, crates = Chain('states-check-' + shared.split(':')[0], shared), Chain.crates
    c.cmd, warnings = 'check', lambda q: sorted(re.findall('^warning.*', q.stderr, re.M))
    # Then one file of each crate changes. That is a small change for the lowest, but there is
    # twice the work now, all of it new, and this machine doesn't know that it is always slow.
    for value, many, loaded in ('12', 4, set()), ('13', 8, crates):
        c.slow(int(value), many)
        want = c.run(args=['-p', 'app'])
        got = c.run({}, args=['-p', 'app'])
        assert warnings(got) == warnings(want) and len(warnings(want)) > 4, (warnings(want), warnings(got))
        assert c.loaded_for(loaded) and c.phase('state_stored') == crates, c.events
    print(f'{c.root.name}: passed; {c.count} cargo runs')


def state_in_the_target():
    """What rustc finds in the target is not missing, although no store has it and Kiri never saw it."""
    c = Case('state-in-the-target', chain, dict(app='app', leaf='low'), f'file://{top}/state-in-the-target/store')
    write(c.root / 'home/config.toml', '')
    libs = [c.ws / n / 'src/lib.rs' for n in ('low', 'mid', 'high', 'app')]
    source, args = [p.read_text() for p in libs], ['-p', 'app']

    def edit(start):
        """Every compile takes a moment again. Of a quicker one Kiri says nothing."""
        for p, text in zip(libs, source):
            p.write_text(text + ''.join(SLOW % (f'LONG{i}', start + i) for i in range(5)))

    def unfinished():
        sessions = [p for p in c.target.glob('debug/incremental/*/s-*') if p.is_dir()]
        assert len(sessions) >= 5, sessions
        for p in sessions:
            p.rename(p.with_name(p.name.rsplit('-', 1)[0] + '-working'))
    cases = [('its own', {}, lambda: None, 'already in the target'),
             ('of another profile', dict(CARGO_PROFILE_DEV_OPT_LEVEL='1'), lambda: None, 'no store has it'),
             ('not finished', {}, unfinished, 'no store has it')]
    for i, (what, profile, change, reason) in enumerate(cases):
        edit(20 * i)
        c.stock.update(profile)
        c.run(args=args)
        for k in profile:
            del c.stock[k]
        change()
        edit(20 * i + 10)
        shutil.rmtree(c.root / 'store', ignore_errors=True)
        empty_own_store(c.root)
        c.run({}, keep=True, args=args)
        # The library and the test of `app` each have their own.
        reasons = [e['reason'] for e in c.events if e['phase'] == 'state_not_loaded']
        assert reasons == [reason] * 5 and not c.phase('state_loaded'), (what, reasons, c.events)
    print(f'state in the target: passed; {c.count} cargo runs')


def state_without_result():
    """The result of a compile is not stored if a file changed meanwhile. Its state is, unless that file could have named one for the assembler."""
    def make(ws, n):
        write(ws / 'Cargo.toml', '[package]\nname="app"\nversion="0.1.0"\nedition="2021"\n[workspace]\n[dependencies]\nmakes={path="makes"}\n')
        write(ws / 'makes/Cargo.toml', '[package]\nname="makes"\nversion="0.1.0"\nedition="2021"\n[lib]\nproc-macro=true\n')
        write(ws / 'makes/src/lib.rs', """#[proc_macro] pub fn file(_: proc_macro::TokenStream)->proc_macro::TokenStream {
    std::fs::write(std::env::var("OUT_DIR").unwrap() + "/made", "made").unwrap();
    r#"include_str!(concat!(env!("OUT_DIR"), "/made"))"#.parse().unwrap()
}
""")
        write(ws / 'build.rs', 'fn main() {println!("cargo::rerun-if-changed=build.rs");}\n')
        write(ws / 'src/main.rs', 'fn main() {}\n')
        # So that a change of one file is a small one.
        for i in range(4):
            write(ws / f'src/part{i}.rs', '')
    c = Case('state-without-result', make, dict(app='app', leaf='app'), f'file://{top}/state-without-result/store')
    write(c.root / 'home/config.toml', '')
    main, edited, c.cmd = c.ws / 'src/main.rs', c.ws / 'src/edited.rs', 'run'
    program = 'mod edited; mod part0; mod part1; mod part2; mod part3;\nfn main() {println!("total {} {}", %s, edited::value());}\n'

    def build(what, phases, total, reason=''):
        """On an empty target: what plain Cargo makes, and what became of the state."""
        want, got = c.run(args=['-p', 'app']), c.run({}, args=['-p', 'app'])
        assert want.stdout == got.stdout == f'total {total}\n', ('wrong restore', what, want.stdout, got.stdout)
        app = [e for e in c.events if e.get('crate') == 'app']
        said = [(e['phase'], e.get('reason')) for e in app]
        assert [p for p, _ in said if p.startswith('state')] == phases, (what, said)
        assert reason in ''.join(r for p, r in said if p == 'library_local'), (what, said)

    def source(value, seed):
        edited.write_text(f'pub fn value()->u64 {{{value}}}\n')
        main.write_text(program % 'makes::file!()' + ''.join(SLOW % (f'LONG{i}', seed + i) for i in range(8)))
    changed = 'source changed during compilation: '
    source(1, 0)
    build('a macro writes', ['state_not_loaded', 'state_stored'], 'made 1', changed)
    source(2, 0)
    build('an edit', ['state_loaded', 'state_not_stored'], 'made 2', changed)

    # An edit after rustc has read the file takes the assembler's file out of it.
    shim, during, blob = c.root / 'rustc', c.root / 'during', c.root / 'blob'
    shim.write_text(shim.read_text().replace('os.execv', """import subprocess
during = %r
if 'app' in a and os.path.exists(during):
    code = subprocess.run([RUSTC, *a]).returncode
    os.rename(during, %r)
    sys.exit(code)
os.execv""".replace('RUSTC', repr(str(sdk / 'rustc'))) % (str(during), str(edited))))
    main.write_text(program % '"none"' + ''.join(SLOW % (f'LONG{i}', 20 + i) for i in range(8)))
    named = 'core::arch::global_asm!(".pushsection ' + RODATA + '", ".globl ' + C + 'control_blob", "' + C + 'control_blob: .incbin \\"%s\\"", ".popsection");\nextern "C" { static control_blob: u8; }\npub fn value()->u64 {(unsafe{control_blob}) as u64}\n' % blob
    blob.write_text('A')
    edited.write_text(named)
    during.write_text('pub fn value()->u64 {0}\n')
    shutil.rmtree(c.root / 'store')
    c.run({}, args=['-p', 'app'])
    phases = [e['phase'] for e in c.events if e.get('crate') == 'app']
    assert 'library_local' in phases and not during.exists() and 'state_stored' not in phases, c.events
    edited.write_text(named)
    blob.write_text('B')
    build('the assembler\'s file', ['state_not_loaded'], 'none 66', 'an incremental compile with assembler includes')
    print(f'state without a result: passed; {c.count} cargo runs')


class Line:
    """A slow line to the server at `url`: everything that comes back shares `rate` bytes per second."""
    def __init__(self, url, rate):
        host, port = url.removeprefix('grpc://').rsplit(':', 1)
        self.server, self.rate, self.free, self.lock = (host, int(port)), rate, 0, threading.Lock()
        self.door = socket.create_server(('127.0.0.1', 0))
        self.url = f'grpc://127.0.0.1:{self.door.getsockname()[1]}'
        threading.Thread(target=self.accept, daemon=True).start()

    def accept(self):
        while True:
            try:
                near = self.door.accept()[0]
            except OSError:
                return
            far = socket.create_connection(self.server)
            for a, b, slow in (near, far, False), (far, near, True):
                threading.Thread(target=self.copy, args=(a, b, slow), daemon=True).start()

    def copy(self, a, b, slow):
        try:
            while data := a.recv(1 << 16):
                if slow:
                    with self.lock:
                        # A thread that sleeps too long does not make the line slower.
                        self.free = max(self.free, time.time() - 0.05) + len(data) / self.rate
                        wait = self.free - time.time()
                    time.sleep(max(0, wait))
                b.sendall(data)
            b.shutdown(socket.SHUT_WR)
        except OSError:
            a.close()
            b.close()


def crowd(ws, n):
    """`last` uses eight others. Each has a file in its state and takes a while to compile."""
    write(ws / 'Cargo.toml', '[workspace]\nresolver="2"\nmembers=["*"]\nexclude=["target"]\n')
    few = [f'few{i}' for i in range(8)]
    for name, mb in [(f, 8) for f in few] + [('wide', 4), ('last', 16)]:
        package(ws / name, name, [(f, f'../{f}') for f in few] if name == 'last' else ())
        write(ws / name / 'src/lib.rs', """pub static DATA: [u8; %d << 20] = *include_bytes!("data");
#[allow(long_running_const_eval)] pub const SLOW: u64 = {let (mut x, mut i) = (1, 0); while i < 1_500_000 {x = x ^ (x << 1) ^ i; i += 1;} x};
""" % mb)
        (ws / name / 'src/data').write_bytes(os.urandom(mb << 20))


def crowded(shared):
    """Many loads share a slow line. That says nothing about the line once they are done, and
    a load that is worth it even with its share of the line goes on."""
    c = Case('crowded', crowd, dict(app='last', leaf='wide'), shared)
    write(c.root / 'home/config.toml', '')
    c.cmd, args = 'build', ['--workspace', '-j16']
    c.run({}, args=args)
    stored = {e['crate']: e for e in c.events if e['phase'] == 'state_stored'}
    assert len(stored) == 10, c.events
    for p in c.ws.glob('*/src/lib.rs'):
        p.write_text(p.read_text().replace('(1, 0)', '(2, 0)'))
    # Alone, `last` takes 15% of its compile to load. For the others the line is too slow
    # while all of them use it, except for `wide`.
    line = Line(shared, stored['last']['bytes'] / (0.15 * stored['last']['compile_ms'] / 1000))
    c.run(dict(KIRI_STORE_URL=line.url), args=args)
    line.door.close()
    loads = [{k: e.get(k) for k in ('crate', 'phase', 'ms', 'reason')} for e in c.events if e['phase'] in ('state_loaded', 'state_not_loaded')]
    assert c.phase('state_loaded') >= {'wide', 'last'}, (line.rate, loads)
    print(f'{c.root.name}: passed; {len(c.phase("state_loaded"))} of 10 loaded')


def located(ws, n):
    """low -> mid -> app. The test prints where functions of `low` panic."""
    write(ws / 'Cargo.toml', '[workspace]\nresolver="2"\nmembers=["low","mid","app"]\nexclude=["target"]\n')
    package(ws / 'low', 'low')
    write(ws / 'low/src/lib.rs', 'pub mod located;\npub mod other;\n')
    write(ws / 'low/src/other.rs', 'pub fn other(x: u32)->u32 {x + 1}\n')
    write(ws / 'low/src/located.rs', """pub fn generic<T: std::fmt::Debug>(v: Option<T>)->T {
    let v = v;
    v.unwrap()
}
#[inline(always)]
pub fn inlined(v: Option<u32>)->u32 {
    let v = v;
    v.unwrap()
}
pub fn own(v: Option<u32>)->u32 {
    v.unwrap()
}
""")
    package(ws / 'mid', 'mid', [('low', '../low')])
    write(ws / 'mid/src/lib.rs', 'pub use low::located;\npub fn through(v: Option<u8>)->u8 {low::located::generic(v)}\npub fn inline(v: Option<u32>)->u32 {low::located::inlined(v)}\n')
    package(ws / 'app', 'app', [('mid', '../mid')])
    write(ws / 'app/src/lib.rs', """#[test] fn places() {
    std::panic::set_hook(Box::new(|p| println!("at {}", p.location().unwrap())));
    let _ = std::panic::catch_unwind(|| mid::located::generic::<u16>(None));
    let _ = std::panic::catch_unwind(|| mid::located::inlined(None));
    let _ = std::panic::catch_unwind(|| mid::located::own(None));
    let _ = std::panic::catch_unwind(|| mid::through(None));
    let _ = std::panic::catch_unwind(|| mid::inline(None));
}
""")


def lines(program):
    """The lines of located.rs in its debug information."""
    if not MAC:
        rows = subprocess.run(['objdump', '--dwarf=decodedline', program], capture_output=True, text=True, check=True).stdout
        return sorted(set(re.findall(r'^located\.rs +(\d+) ', rows, re.M)))
    # The program only names the object files, and this reads them.
    apart = program.with_name('lines.dSYM')
    q = subprocess.run(['dsymutil', program, '-o', apart], capture_output=True, text=True, check=True)
    assert 'warning' not in q.stderr, q.stderr
    rows, found = subprocess.run(['dwarfdump', '--debug-line', apart], capture_output=True, text=True, check=True).stdout, set()
    shutil.rmtree(apart)
    for table in rows.split('debug_line[')[1:]:
        files = {n for n, name in re.findall(r'file_names\[ *(\d+)\]:\s+name: "(.*)"', table) if name.endswith('located.rs')}
        found |= {line for line, file in re.findall(r'^0x\w+ +(\d+) +\d+ +(\d+) ', table, re.M) if file in files}
    return sorted(found)


def shared_edits(shared):
    """Results from one machine's earlier state, restored by machines with none or with other state."""
    c = Case('shared-' + shared.split(':')[0], located, dict(app='app', leaf='low'), shared)
    write(c.root / 'home/config.toml', '')
    low, mid = c.ws / 'low/src/located.rs', c.ws / 'mid/src/lib.rs'
    show, good, above, differ = ['-p', 'app', '--', '--nocapture'], low.read_text(), mid.read_text(), 0

    def places(q):
        """Panic locations, and the lines of `low` in the debug information of the test."""
        test = c.ws / re.search(r'Running unittests .*\((.*)\)', q.stderr)[1]
        found = re.findall('^at .*', q.stdout, re.M), lines(test)
        assert len(found[0]) == 5 and found[1], found
        return found

    edits = dict(comment_after=good + '// comment\n', comment_between=good.replace('#[inline', '// one\n// two\n#[inline'),
                 comment_before='// one\n// two\n' + good, item=good + 'pub fn more()->u32 {5}\n')
    for level in '02':
        c.stock['CARGO_PROFILE_DEV_OPT_LEVEL'] = level
        for what, after in edits.items():
            for before, now in ((good, after), (after, good)):
                here = c.root / f'{level}-{what}-{now == good}'

                here.mkdir()

                def machine(name, store):
                    """Build with the target that this machine kept, if there is one."""
                    (here / store).mkdir(mode=0o700, exist_ok=True)
                    c.use(f'{here.name}-{name}')
                    return c.run(dict(KIRI_STORE_URL=f'file://{here / store}'), args=show, keep=True)

                def entry(crate):
                    """Where a store keeps the library, and which one it has."""
                    found = {}
                    for p in (here / 'a-store/entries').iterdir():
                        m = json.loads(p.read_text())
                        record = here / f'a-store/objects/{m["hash"]}-{m["size"]}.zst'
                        files = json.loads(subprocess.run(['zstd', '-dc', record], capture_output=True, check=True).stdout)['files']
                        if files[0]['name'] == 'inputs.json' or any(f'lib{crate}-' in f['name'] for f in files):
                            found[p] = p.read_bytes(), files[0]['name'] == 'inputs.json'
                    return found

                # The same edit in plain Cargo, and on machine A with an empty target.
                c.use(None)
                low.write_text(before)
                c.run(args=show)
                low.write_text(now)
                want = places(c.run(keep=True, args=show))
                fresh = places(c.run(args=show))
                clean = c.contents()
                assert want[0] == fresh[0], (what, want, fresh)
                low.write_text(before)
                machine('a', 'a-store')
                low.write_text(now)
                assert places(machine('a', 'a-store')) == want, what
                assert c.phase('library_published') >= {'low'}
                kept = c.libraries()
                differ += c.contents() != clean

                # A machine with an empty target restores everything, then compiles a dependent.
                assert places(machine('none', 'a-store')) == want and c.phase('library_hit') >= {'low', 'mid', 'app'}
                assert c.libraries() == kept
                mid.write_text(above + 'pub fn added()->u32 {1}\n')
                assert places(machine('none', 'a-store')) == want, what
                assert 'low' not in c.compiled(False) and 'mid' in c.compiled(False)

                # State for `mid` that was made on another result for `low`.
                mid.write_text(above)
                machine('b', 'b-store')
                mid.write_text(above + 'pub fn added()->u32 {2}\n')
                os.utime(low)  # Cargo asks for it again, and the other store answers.
                q = machine('b', 'a-store')
                assert places(q) == want and 'low' in c.phase('library_hit') and 'mid' in c.compiled(False)
                q = machine('b', 'a-store')
                assert not c.argv
                mid.write_text(above)

                # The first result for a key stays, unless it is damaged.
                products = {p: b for p, (b, listing) in entry('low').items() if not listing}
                for p, (_, listing) in entry('low').items():
                    if listing:
                        p.unlink()
                machine('c', 'a-store')
                assert 'low' in c.compiled(False) and products and all(p.read_bytes() == b for p, b in products.items())
                assert places(machine('d', 'a-store')) == want
                assert {k: v for k, v in c.libraries().items() if 'low' in k} == {k: v for k, v in kept.items() if 'low' in k}
                c.use(None)
                shutil.rmtree(here)
                for p in c.root.glob('target-*'):
                    shutil.rmtree(p)
    low.write_text(good)
    assert differ, 'state never changed a result'
    print(f'{c.root.name}: passed; {differ} of {4 * len(edits)} edits gave other bytes than clean Cargo')


def control(label, make, names, shared):
    c = Case(label, make, names, shared)
    n, size = names, 3 if make is many else 1
    libs = {n['leaf'], n['middle']} | ({n[k] for k in ('clib', 'macros', 'expands', 'above', 'asm')} if c.many else set())
    lib, part = c.app / 'src/lib.rs', c.leaf / 'src/part.rs'

    c.run()
    stock, stock_argv = c.libraries(), sorted(c.argv)
    c.run(dict(KIRI='off'))
    assert sorted(c.argv) == stock_argv and c.libraries() == stock and not c.events

    c.run({})
    assert c.phase('library_published') >= libs, [(e['crate'], e['reason']) for e in c.events if e.get('phase') == 'library_local']
    assert c.libraries() == stock
    assert c.harnesses() == size

    # A new job: empty target, populated store, one edit.
    c.edit(lib, 'pub fn total', '// one\npub fn total')
    q = c.run({})
    assert 'verdict ... ok' in q.stdout and not notices(q)
    assert c.phase('library_hit') >= libs and not set(c.compiled(False)) & libs, c.compiled(False)
    assert {k: v for k, v in c.libraries().items() if n['app'] not in k} == {k: v for k, v in stock.items() if n['app'] not in k}
    assert c.harnesses() == size
    # Nothing to do on that target, with the worker, with its switch off, and without it.
    for extra in ({}, dict(KIRI='off'), None):
        q = c.run(extra, keep=True, again=True)
        assert not c.argv and 'verdict ... ok' in q.stdout

    # Changed dependency, also in a second module file.
    c.edit(part, '42', '43')
    q = c.run({}, 101)
    assert 'verdict ... FAILED' in q.stdout
    assert {n['leaf'], n['middle']} <= set(c.compiled(False)) and n['leaf'] not in c.phase('library_hit')
    q = c.run({}, 101, keep=True, again=True)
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
    # A command found that out, or the session before any asked.
    assert not c.phase('library_hit') and any(e['phase'] == 'library_store_error' for e in c.events)
    assert c.phase('library_published'), 'not kept in the local store'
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
    # An object that is gone is a miss, and then stored again.
    for p in (c.root / 'front/objects').iterdir():
        p.unlink()
    q = c.run(dict(front, KIRI_STORE_URL=''))
    assert not notices(q) and not c.phase('library_store_error') and c.phase('library_published') >= libs
    c.run(dict(front, KIRI_STORE_URL=''))
    assert c.phase('library_hit') >= libs
    for p in (c.root / 'front/objects').iterdir():
        p.write_bytes(b'?' * p.stat().st_size)
    c.run(dict(front, KIRI_STORE_URL=''))
    assert not c.phase('library_hit') and set(c.compiled(False)) >= libs
    c.run(front)
    assert c.phase('library_hit') >= libs

    # A command that cannot be stored says why.
    c.run({}, args=['--config', 'build.rustflags=["-C", "remark=inline"]'])
    reasons = {e['reason'] for e in c.events if e.get('phase') == 'library_local'}
    assert reasons == {'argument -C remark=inline'}, reasons

    c.run({}, args=['--workspace'])
    print(f'{label}: passed; {len(libs)} libraries restored, {c.count} cargo runs')


ROLES = ('leaf', 'middle', 'clib', 'macros', 'expands', 'above', 'asm', 'app')
STORES = [('file', f'file://{top}/shared')] + ([('reapi', remote)] if remote else [])
# The longest first.
cases = dict(state_in_the_target=state_in_the_target)
for kind, url in STORES:
    cases |= {f'{case.__name__}-{kind}': partial(case, url) for case in (
        states, states_crash, shared_edits, key_controls, incremental, macro_controls, check_controls, states_check)}
    cases |= {
        f'first-{kind}': partial(control, f'{kind}-first', many, {r: r + '_a' for r in ROLES}, url),
        f'renamed-{kind}': partial(control, f'{kind}-renamed', many, dict(zip(ROLES, ('oak', 'elm', 'ash', 'fir', 'yew', 'bay', 'bud', 'fig'))), url),
        f'unrelated-{kind}': partial(control, f'{kind}-unrelated', single, dict(app='report', middle='shape', leaf='unit'), url)}
    cases |= {f'{case.__name__}-{kind}': partial(case, url) for case in (
        target_controls, watched, selections, killed, below_dynamic, pipeline)}
cases |= dict(states_damaged=partial(states_damaged, STORES[0][1]), state_without_result=state_without_result, sources=sources)
try:
    (top / 'shared').mkdir(mode=0o700)
    (top / 'sources').mkdir(mode=0o700)
    side_by_side({case: cases[case] for case in chosen or cases})
    if remote and remote.startswith('grpc:') and not chosen:
        # It measures how long things take.
        crowded(remote)
except BaseException:
    print('kept', top, file=sys.stderr)
    raise
shutil.rmtree(top)
