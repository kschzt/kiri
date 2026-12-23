"""Proc macros, build-script programs, binaries and test harnesses in combined runner mode, on Linux with a C compiler:

    python3 -I host_links.py WORKER SDK_BIN [CASE...]

Three generated workspaces: one, a renamed copy, and an unrelated shape. After
every change the result must equal what plain Cargo builds at the same paths.
"""
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time

worker, sdk = (Path(a).resolve(strict=True) for a in sys.argv[1:3])
# `kiri` starts Cargo itself; any other name is only the compiler wrapper.
front = worker if worker.name == 'kiri' else sdk / 'cargo'
top = Path(tempfile.mkdtemp(prefix='host-links.')).resolve()

LAUNCHER = worker.read_bytes()
SHIM = '''#!/usr/bin/python3 -I
import json, os, sys
a = sys.argv[1:]
if '--crate-name' in a and '___' not in a:
    with open(os.environ['CONTROL_LOG'], 'a') as f:
        f.write(json.dumps(a) + '\\n')
os.execv(RUSTC, [RUSTC, *a])
'''
# Between Cargo and the worker: compiles the crates in CONTROL_APART as Cargo 1.102 does.
FRONT = '''#!/usr/bin/python3 -I
import os, sys
a, apart, out = sys.argv[1:], os.environ['CONTROL_APART'].split(), []
for i, w in enumerate(a):
    out.append(w)
    if a[i - 1] == '--extern' and w.endswith('.rlib') and w.split('=')[0] in apart and w[:-4] + 'rmeta' not in a:
        out += ['--extern', w[:-4] + 'rmeta']
if '--emit=dep-info,metadata,link' in a and a[a.index('--crate-name') + 1] in apart and 'embed-metadata=no' not in a:
    out += ['-Z', 'embed-metadata=no']
worker = os.environ.get('CONTROL_WORKER')
out = [worker, *out] if worker else out
os.execv(out[0], out)
'''
ARCHIVE = '''use std::process::Command;
fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    assert!(Command::new("cc").args(["-fPIC", "-c", "c.c", "-o"]).arg(format!("{out}/c.o")).status().unwrap().success());
    assert!(Command::new("ar").args(["crsD"]).arg(format!("{out}/libcontrolc.a")).arg(format!("{out}/c.o")).status().unwrap().success());
    println!("cargo::rerun-if-changed=c.c");
    println!("cargo::rustc-link-search=native={out}");
    println!("cargo::rustc-link-lib=static:-bundle=controlc");
}
'''


def write(p, text):
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(text)


def package(d, name, body=''):
    write(d / 'Cargo.toml', f'[package]\nname="{name}"\nversion="0.1.0"\nedition="2021"\n{body}\n')


def many(ws, n):
    """macro -> words and a C archive; generated's build script -> words; app -> both."""
    write(ws / 'Cargo.toml', '[workspace]\nresolver="2"\nmembers=["*"]\nexclude=["target"]\n')
    package(ws / n['words'], n['words'], '[features]\nloud=[]')
    write(ws / n['words'] / 'src/lib.rs', 'pub fn word()->i32 {if cfg!(feature="loud") {400} else {40}}\n')
    package(ws / n['native'], n['native'], 'build="build.rs"')
    write(ws / n['native'] / 'build.rs', ARCHIVE)
    write(ws / n['native'] / 'c.c', 'int control_c(void) { return 2; }\n')
    write(ws / n['native'] / 'src/lib.rs', 'extern "C" { fn control_c()->i32; }\npub fn two()->i32 {unsafe{control_c()}}\n')
    package(ws / n['macro'], n['macro'], f'[lib]\nproc-macro=true\n[dependencies]\n{n["words"]}={{path="../{n["words"]}"}}\n{n["native"]}={{path="../{n["native"]}"}}')
    write(ws / n['macro'] / 'src/lib.rs', f'use proc_macro::TokenStream;\n#[proc_macro] pub fn answer(_: TokenStream)->TokenStream {{format!("{{}}", {n["words"]}::word() + {n["native"]}::two() + 0).parse().unwrap()}}\n')
    package(ws / n['generated'], n['generated'], f'[build-dependencies]\n{n["words"]}={{path="../{n["words"]}"}}')
    write(ws / n['generated'] / 'build.rs', f'fn main() {{std::fs::write(std::env::var("OUT_DIR").unwrap()+"/n", format!("{{}}", {n["words"]}::word() + 1)).unwrap(); println!("cargo::rerun-if-changed=build.rs");}}\n')
    write(ws / n['generated'] / 'src/lib.rs', 'pub const TEXT: &str = include_str!(concat!(env!("OUT_DIR"), "/n"));\n')
    package(ws / n['app'], n['app'], f'[dependencies]\n{n["macro"]}={{path="../{n["macro"]}"}}\n{n["generated"]}={{path="../{n["generated"]}"}}')
    write(ws / n['app'] / 'src/lib.rs', f'pub fn answer()->i32 {{{n["macro"]}::answer!()}}\n#[test] fn verdict() {{assert_eq!((answer(), {n["generated"]}::TEXT), (42, "41"));}}\n')
    return dict(app=ws / n['app'], macro=ws / n['macro'] / 'src/lib.rs', script=ws / n['generated'] / 'build.rs',
                words=ws / n['words'] / 'src/lib.rs', c=ws / n['native'] / 'c.c', manifest=ws / n['macro'] / 'Cargo.toml', links=3)


def single(ws, n):
    """A root package whose own build script uses a dependency; the macro has none."""
    package(ws, n['app'], f'build="make/main.rs"\n[workspace]\n[dependencies]\n{n["macro"]}={{path="deep/m"}}\n[build-dependencies]\n{n["words"]}={{path="deep/w"}}')
    package(ws / 'deep/w', n['words'], '[features]\nloud=[]')
    write(ws / 'deep/w/src/lib.rs', 'pub fn word()->i32 {if cfg!(feature="loud") {400} else {40}}\n')
    package(ws / 'deep/m', n['macro'], '[lib]\nproc-macro=true')
    write(ws / 'deep/m/src/lib.rs', 'use proc_macro::TokenStream;\n#[proc_macro_derive(Answer)] pub fn answer(_: TokenStream)->TokenStream {format!("impl A {{pub fn n()->i32 {{{}}}}}", 42 + 0).parse().unwrap()}\n')
    write(ws / 'make/main.rs', f'fn main() {{println!("cargo::rustc-env=WORD={{}}", {n["words"]}::word() + 1);}}\n')
    write(ws / 'src/lib.rs', f'#[derive({n["macro"]}::Answer)] pub struct A;\n#[test] fn verdict() {{assert_eq!((A::n(), env!("WORD")), (42, "41"));}}\n')
    return dict(app=ws, macro=ws / 'deep/m/src/lib.rs', script=ws / 'make/main.rs', words=ws / 'deep/w/src/lib.rs',
                c=None, manifest=None, links=2)


class Case:
    def __init__(self, label, make, names):
        self.root, self.count = top / label, 0
        self.ws = self.root / 'ws'
        self.target = self.ws / 'target'
        self.at, self.n = make(self.ws, names), names
        shim = self.root / 'rustc'
        write(shim, SHIM.replace('RUSTC', repr(str(sdk / 'rustc'))))
        shim.chmod(0o755)
        write(self.root / 'home/config.toml', '[build]\nincremental=false\n')
        self.stock = dict(PATH=f'{sdk}:/usr/bin:/bin', HOME=str(self.root), CARGO_HOME=str(self.root / 'home'),
                          RUSTC=str(shim), LC_ALL='C', TMPDIR=str(self.root))
        self.on = dict(RUSTC_WRAPPER=str(worker), CONTROL_WORKER=str(worker), KIRI_STORE_URL=f'file://{self.root}/store')

    def run(self, on=True, rc=0, keep=False, command='test', args=None, **extra):
        """cargo test, normally from an empty target; return (exit code, linked files).

        A build script's launcher counts as the program it starts.
        """
        if not keep:
            shutil.rmtree(self.target, ignore_errors=True)
        self.count += 1
        # The store that `kiri` keeps by itself starts empty each time.
        shutil.rmtree(self.root / '.cache', ignore_errors=True)
        log, events = self.root / f'{self.count}.rustc', self.root / f'{self.count}.events'
        env = dict(self.stock, CONTROL_LOG=str(log), KIRI_RUN_ID=str(self.count), **extra)
        if on:
            env.update(self.on, KIRI_NATIVE_METRICS=str(events), **extra)
        # Another wrapper that the case puts in front of the worker stays in charge.
        program = front if on and 'RUSTC_WRAPPER' not in extra else sdk / 'cargo'
        q = self.q = subprocess.run([program, command, '--offline', *(args or ['--lib', '-p', self.n['app']])], cwd=self.ws, env=env, capture_output=True, text=True)
        assert rc is None or q.returncode == rc, (self.count, q.returncode, q.stdout[-1500:], q.stderr[-3000:])
        self.settle()
        argv = self.argv = [json.loads(s) for s in log.read_text().splitlines()] if log.exists() else []
        kind = lambda a: a[a.index('--crate-type') + 1] if '--crate-type' in a else 'test'
        self.links = [a[a.index('--crate-name') + 1] for a in argv if kind(a) in ('proc-macro', 'bin')]
        self.tests = sorted(a[a.index('--crate-name') + 1] for a in argv if '--test' in a)
        self.others = [a[a.index('--crate-name') + 1] for a in argv if kind(a) == 'lib']
        self.events = [json.loads(s) for s in events.read_text().splitlines()] if events.exists() else []
        files, self.launchers = {}, set()
        for p in self.target.rglob('*'):
            if p.is_file() and p.stat().st_mode & 0o100 and (args or not p.name.startswith(self.n['app'])) and p.suffix != '.program':
                data = p.read_bytes()
                if data == LAUNCHER:
                    self.launchers.add(str(p))
                    program, = p.parent.glob('*.program')
                    data = program.read_bytes()
                files[str(p.relative_to(self.target))] = (hashlib.sha256(data).hexdigest(), p.stat().st_mode)
        return q.returncode, files

    def runs(self, what):
        return sorted(e['package'] for e in self.events if e.get('phase') == what)

    def settle(self):
        """Wait for uploads that go on after Cargo has ended."""
        mine, home = f'KIRI_RUN_ID={self.count}\0'.encode(), f'HOME={self.root}\0'.encode()
        deadline = time.time() + 120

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

    def local(self):
        return [(e.get('crate'), e.get('reason')) for e in self.events if e.get('phase') in ('library_local', 'local_exec_attempt', 'library_store_error')]


def with_runs(c, stock):
    """Restored programs together with restored runs of them."""
    script, text = c.at['script'], c.at['script'].read_text()
    # The job that compiled a script stored its run; a job that restores it finds that run.
    shutil.rmtree(c.root / 'store')
    assert c.run() == stock and c.launchers and c.links
    stored = c.runs('script_published')
    assert stored and not c.runs('script_hit'), c.events
    for keep in (False, True):
        if keep:
            # The output path now holds a launcher.
            os.utime(script)
        assert c.run(keep=keep) == stock and not c.links and c.launchers
        assert keep or c.runs('script_hit') == stored, (stored, c.events)
        assert not c.runs('script_published')
    # Compiled over the launcher: the new program is stored, not the launcher.
    script.write_text(text.replace('+ 1', '+ 2'))
    assert c.run(rc=101, keep=True) and len(c.links) == 1 and c.launchers
    # A run is stored only when OUT_DIR started empty, so it takes one more job.
    got = c.run(rc=101)
    assert not c.links and c.launchers
    assert c.run(rc=101) == got == c.run(on=False, rc=101)
    assert c.run(rc=101) == got and not c.links and c.runs('script_hit') == stored
    stored = {p.name.split('-')[0] for p in (c.root / 'store/objects').iterdir()}
    assert stored and hashlib.sha256(LAUNCHER).hexdigest() not in stored
    # A script that does not compile: one report, no launcher in its place.
    script.write_text(text + 'fn broken()->i32 {"text"}\n')
    c.run(on=False, rc=101)
    want = c.q.stderr.count('E0308')
    for keep in (False, True):
        script.write_text(text)
        c.run(keep=keep)
        before = c.launchers
        script.write_text(text + 'fn broken()->i32 {"text"}\n')
        c.run(rc=101, keep=keep)
        assert c.q.stderr.count('E0308') == want and (keep or len(c.launchers) < len(before)), c.q.stderr
    script.write_text(text)
    # The worker turned off runs the same programs.
    assert c.run() == stock and c.run(keep=True, KIRI='off') == stock


def library(where, value):
    """libcontrolprobe.a in this directory; control_probe() returns the value."""
    where.mkdir(parents=True, exist_ok=True)
    write(where.parent / 'p.c', f'int control_probe(void) {{ return {value}; }}\n')
    subprocess.run(['cc', '-fPIC', '-c', 'p.c', '-o', 'p.o'], cwd=where.parent, check=True)
    subprocess.run(['ar', 'crsD', str(where / 'libcontrolprobe.a'), 'p.o'], cwd=where.parent, check=True)


def searches(probe):
    """Every way to have the linker search `early` before `late`. Only `late` has the library."""
    late, early = probe / 'late', probe / 'early'
    library(late, 1)
    whole = '-Clink-arg=-Wl,--no-gc-sections,--whole-archive,-lcontrolprobe,--no-whole-archive'
    forms = {'LIBRARY_PATH': '', '-L': '-Clink-arg=-L{}', '-L in two arguments': '-Clink-arg=-L -Clink-arg={}',
             '-L for the linker': '-Clink-arg=-Wl,-L,{}', '-B': '-Clink-arg=-B{}'}
    for form, flag in forms.items():
        shutil.rmtree(early, ignore_errors=True)
        early.mkdir()
        extra = dict(RUSTFLAGS=' '.join([flag.format(early), flag.format(late), whole]))
        if not flag:
            extra['LIBRARY_PATH'] = f'{early}:{late}'
        yield form, extra


def control(label, make, names):
    c = Case(label, make, names)
    at, count = c.at, c.at['links']
    stock = c.run(on=False)
    assert len(c.links) == count and len(stock[1]) >= count, (c.links, stock)
    assert c.run() == stock and len(c.links) == count, c.links
    assert c.run() == stock, 'restored files differ'
    assert not c.links, (c.links, c.local())
    assert 'verdict ... ok' in c.q.stdout

    changes = 0

    def changed(what, relinked, change, undo, **extra):
        """After `change` exactly `relinked` programs link, and the result is plain Cargo's."""
        nonlocal changes
        change()
        want = c.run(on=False, rc=None, **extra)
        got = c.run(rc=None, **extra)
        assert got == want, 'wrong restore: ' + what
        assert len(c.links) == relinked, (what, c.links, c.local())
        assert c.run(rc=None, **extra) == want and not c.links, (what, 'not restored', c.links, c.local())
        undo()
        changes += 1

    def edit(what, path, a, b, relinked, verdict=101, **extra):
        text = path.read_text()
        assert a in text

        def change():
            path.write_text(text.replace(a, b))
        changed(what, relinked, change, lambda: path.write_text(text), **extra)
        assert c.q.returncode == verdict, (what, c.q.returncode)

    edit('macro source', at['macro'], '+ 0', '+ 1', 1)
    edit('build script source', at['script'], '+ 1', '+ 2', 1)
    edit('dependency', at['words'], '{40}', '{50}', 2 if at['c'] else 1)
    if at['c']:
        edit('static library', at['c'], 'return 2', 'return 3', 1)
        edit('feature', at['manifest'], f'path="../{names["words"]}"', f'path="../{names["words"]}", features=["loud"]', 2)

    # The linker: its arguments, itself, and the files only it knows about.
    nothing = lambda: None
    changed('linker argument', count, nothing, nothing, RUSTFLAGS='-Clink-arg=-Wl,--build-id=none')
    cc = c.root / 'bin/cc'
    script = '#!/bin/sh\nexec /usr/bin/cc "$@"%s\n'
    path = f'{c.root}/bin:' + c.stock['PATH']

    def tool(p, text):
        write(p, text)
        p.chmod(0o755)
    changed('linker found first in PATH', count, lambda: tool(cc, script % ''), nothing, PATH=path)
    changed('contents of that linker', count, lambda: tool(cc, script % ' -Wl,--build-id=md5'), nothing, PATH=path)
    named = c.root / 'other-cc'
    flag = f'-Clinker={named}'
    changed('named linker', count, lambda: tool(named, script % ''), nothing, RUSTFLAGS=flag)
    changed('contents of the named linker', count, lambda: tool(named, script % ' -Wl,--build-id=uuid -Wl,--build-id=md5'), nothing, RUSTFLAGS=flag)
    crt = c.root / 'crt'
    crt.mkdir()
    found = subprocess.run(['cc', '-print-file-name=crti.o'], capture_output=True, text=True, check=True).stdout.strip()

    def runtime(data):
        (c.root / 'data').write_text(data)
        subprocess.run(['objcopy', '--add-section', f'.control={c.root}/data', '--set-section-flags', '.control=alloc,readonly', found, str(crt / 'crti.o')], check=True)
    flag = f'-Clink-arg=-B{crt}'
    changed('C runtime directory', count, lambda: runtime('one!'), nothing, RUSTFLAGS=flag)
    changed('C runtime object', count, lambda: runtime('two!'), nothing, RUSTFLAGS=flag)

    # A library of the same name appears in a directory the linker searches earlier.
    probe = c.root / 'probe'

    def linker_script():
        library(probe / 'elsewhere', 3)
        write(probe / 'early/libcontrolprobe.so', f'GROUP ( {probe}/elsewhere/libcontrolprobe.a )\n')
    for form, extra in searches(probe):
        changed('later directory, ' + form, count, nothing, nothing, **extra)
        changed('earlier directory, ' + form, count, lambda: library(probe / 'early', 2), nothing, **extra)
    changed('linker script instead of an archive', count, linker_script, nothing, **extra)

    # A linker that cannot list its inputs: an ordinary build, nothing stored.
    tool(cc, '#!/bin/sh\ncase "$*" in *--help*) exit 0;; *--dependency-file*) exit 1;; esac\nexec /usr/bin/cc "$@"\n')
    for _ in range(2):
        assert c.run(PATH=path) == stock and len(c.links) == count
    # A compiler error is the compiler's.
    text = at['macro'].read_text()
    at['macro'].write_text(text + 'fn broken()->i32 {"text"}\n')
    assert c.run(rc=None)[0] == c.run(on=False, rc=None)[0] == 101 and 'E0308' in c.q.stderr
    at['macro'].write_text(text)
    assert c.run() == stock and not c.links
    with_runs(c, stock)
    print(f'{label}: passed; {count} links restored, {changes} changes missed and matched Cargo, {c.count} cargo runs')


def tests(ws, n):
    """leaf -> middle -> app with a binary and an integration test; alone uses nothing."""
    write(ws / 'Cargo.toml', '[workspace]\nresolver="2"\nmembers=["*"]\nexclude=["target"]\n')
    for name, needs in ((n['leaf'], None), (n['middle'], n['leaf']), (n['app'], n['middle']), (n['alone'], None)):
        package(ws / name, name, f'[dependencies]\n{needs}={{path="../{needs}"}}' if needs else '')
        write(ws / name / 'src/lib.rs', f'pub fn n()->i32 {{{f"{needs}::n()" if needs else 5}}}\n#[test] fn inside() {{assert_eq!(n(), 5);}}\n')
    write(ws / n['app'] / 'src/bin/tool.rs', f'fn main() {{println!("{{}}", {n["app"]}::n());}}\n')
    write(ws / n['app'] / 'tests/outside.rs', f'''#[test] fn outside() {{
    let o = std::process::Command::new(env!("CARGO_BIN_EXE_tool")).output().unwrap();
    assert_eq!(String::from_utf8(o.stdout).unwrap(), format!("{{}}\\n", {n["app"]}::n()));
    std::fs::write(concat!(env!("CARGO_TARGET_TMPDIR"), "/x"), "").unwrap();
}}
''')
    return dict(app=ws / n['app'], leaf=ws / n['leaf'] / 'src/lib.rs', script=None)


def executables(label, names):
    c = Case(label, tests, names)
    n, leaf, lib = names, c.at['leaf'], c.at['app'] / 'src/lib.rs'
    every = dict(args=['--workspace', '--tests', '--no-fail-fast'])
    alone, linked = [n['alone']], sorted([n['leaf'], n['middle'], n['app'], 'outside', 'tool'])

    def verdicts():
        return sorted(s for s in c.q.stdout.splitlines() if re.match(r'test \S+ \.\.\. ', s))
    stock = c.run(on=False, **every)
    said = verdicts()
    assert len(said) == 5 and c.tests == sorted(alone + linked) and c.links == ['tool'], (said, c.tests, c.links)
    assert c.run(**every) == stock and c.tests == sorted(alone + linked)
    assert c.run(**every) == stock and not c.tests and not c.links and verdicts() == said, (c.tests, c.links, c.local())

    # A changed library: every program that links it is built again, and no other.
    text = leaf.read_text()
    leaf.write_text(text.replace(' 5}', ' 6}').replace('{5}', '{6}'))
    want = c.run(on=False, rc=101, **every)
    failed = verdicts()
    assert c.run(rc=101, **every) == want and verdicts() == failed != said
    assert c.tests == linked and c.links == ['tool'], (c.tests, c.links)
    assert c.run(rc=101, **every) == want and verdicts() == failed and not c.tests and not c.links
    leaf.write_text(text)
    # Only the top crate changed.
    old = lib.read_text()
    lib.write_text(old + '// edited\n')
    want = c.run(on=False, **every)
    assert c.run(**every) == want and c.tests == sorted([n['app'], 'outside', 'tool']), c.tests
    lib.write_text(old)

    # Incremental compiles make a different program, so they have their own entries.
    kept = dict(every, CARGO_INCREMENTAL='1')
    c.run(**kept)
    assert c.tests == sorted(alone + linked) and verdicts() == said
    c.run(**kept)
    assert not c.tests and verdicts() == said, (c.tests, c.local())
    assert c.run(**every) == stock and not c.tests

    # A library of the same name appears in a directory the linker searches earlier.
    lib.write_text(old + '''#[cfg(test)] extern "C" {fn control_probe()->i32;}
#[test] fn probe() {assert_eq!(unsafe {control_probe()}, 1);}
''')
    for form, extra in searches(c.root / 'probe'):
        job = dict(every, **extra)
        c.run(**job)
        c.run(**job)
        assert not c.tests and 'probe ... ok' in c.q.stdout, (form, c.tests, c.local())
        library(c.root / 'probe/early', 2)
        c.run(rc=101, **job)
        assert n['app'] in c.tests and 'probe ... FAILED' in c.q.stdout, (form, 'stale harness')
    lib.write_text(old)

    # A macro that reads files next to the tests and examples of its caller.
    app = c.at['app']
    package(c.ws / 'reads', 'reads', '[lib]\nproc-macro=true\n')
    write(c.ws / 'reads/src/lib.rs', '''use proc_macro::TokenStream;
#[proc_macro] pub fn read(name: TokenStream)->TokenStream {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let name = name.to_string(); let name = name.trim_matches('"');
    std::fs::read_to_string(format!("{dir}/{name}")).unwrap().parse().unwrap()
}
''')
    manifest = app / 'Cargo.toml'
    manifest.write_text(manifest.read_text() + '\n[dev-dependencies]\nreads={path="../reads"}\n')
    lib.write_text(old + '#[test] fn data() {assert_eq!(reads::read!("tests/data"), 1);}\n')
    write(app / 'examples/show.rs', '#[test] fn unused() {}\nfn main() {assert_eq!(reads::read!("examples/data"), 1);}\n')
    write(app / 'tests/data', '1')
    write(app / 'examples/data', '1')
    c.run(**every)
    c.run(**every)
    assert not c.tests and 'data ... ok' in c.q.stdout, (c.tests, c.local())
    write(app / 'tests/data', '2')
    c.run(rc=101, **every)
    assert n['app'] in c.tests and 'data ... FAILED' in c.q.stdout, 'stale harness'
    write(app / 'tests/data', '1')
    build = dict(args=['--workspace', '--no-run'])  # builds examples as programs
    c.run(**build)
    assert 'show' in c.links
    c.run(**build)
    assert 'show' not in c.links, c.local()
    write(app / 'examples/data', '2')
    c.run(**build)
    assert 'show' in c.links, 'stale example'
    lib.write_text(old)
    print(f'{label}: passed; {len(alone + linked)} harnesses restored, {c.count} cargo runs')


def separate_metadata():
    """One library has its metadata only in a file beside it, another one inside."""
    c = Case('metadata', many, {r: r + '_m' for r in ROLES})
    front = c.root / 'front'
    write(front, FRONT)
    front.chmod(0o755)
    extra = dict(RUSTC_WRAPPER=str(front), RUSTC_BOOTSTRAP='1', CONTROL_APART='words_m')
    words, macro = c.at['words'], c.at['macro']
    words.write_text(words.read_text() + 'pub const EXTRA: i32 = 0;\n')
    macro.write_text(macro.read_text().replace('+ 0', '+ words_m::EXTRA'))
    # The library and its metadata, wherever this Cargo keeps them.
    both = lambda: {p.suffix: p.read_bytes() for p in c.target.rglob('libwords_m-*') if p.is_file()}
    stock = c.run(on=False, **extra)
    files = both()
    assert set(files) == {'.rlib', '.rmeta'}, set(files)
    assert c.run(**extra) == stock and len(c.links) == 3
    assert c.run(**extra) == stock and not c.links and not c.others, c.local()
    assert both() == files and 'verdict ... ok' in c.q.stdout
    # A constant is only in the metadata.
    words.write_text(words.read_text().replace('EXTRA: i32 = 0', 'EXTRA: i32 = 1'))
    want = c.run(on=False, rc=101, **extra)
    assert c.run(rc=101, **extra) == want != stock and 'macro_m' in c.links, c.links
    # A new job links an edited program against the restored libraries.
    macro.write_text(macro.read_text() + '// edited\n')
    want = c.run(on=False, rc=101, **extra)
    assert c.run(rc=101, **extra) == want and c.links == ['macro_m'] and not c.others, (c.links, c.others)
    print(f'metadata: passed; {c.count} cargo runs')


def libraries():
    """Shared and static libraries, alone and together with a Rust one in one command."""
    names = dict(words='grain', native='seed', app='all', shared='only_shared', static='only_static')
    kinds = {'all': '"lib", "cdylib", "staticlib"', 'only_shared': '"cdylib"', 'only_static': '"staticlib"', 'only_rust': '"dylib"'}

    def make(ws, n):
        write(ws / 'Cargo.toml', '[workspace]\nresolver="2"\nmembers=["*"]\nexclude=["target"]\n')
        package(ws / 'grain', 'grain')
        write(ws / 'grain/src/lib.rs', 'pub fn word()->i32 {40}\n')
        package(ws / 'seed', 'seed', 'build="build.rs"')
        write(ws / 'seed/build.rs', ARCHIVE)
        write(ws / 'seed/c.c', 'int control_c(void) { return 2; }\n')
        write(ws / 'seed/src/lib.rs', 'extern "C" { fn control_c()->i32; }\npub fn two()->i32 {unsafe{control_c()}}\n')
        for name, types in kinds.items():
            package(ws / name, name, f'[lib]\ncrate-type=[{types}]\n[dependencies]\ngrain={{path="../grain"}}\nseed={{path="../seed"}}')
            write(ws / name / 'src/lib.rs', f'#[no_mangle] pub extern "C" fn {name}_answer()->i32 {{grain::word() + seed::two()}}\n')

    c = Case('libraries', make, names)
    # Cargo puts a second name of some of these in target/debug.
    made = lambda: {str(p.relative_to(c.target)): hashlib.sha256(p.read_bytes()).hexdigest()
                    for p in (c.target / 'debug').rglob('lib*') if p.suffix in ('.a', '.so', '.rlib')}

    def build(on=True):
        c.run(on, command='build', args=['--workspace'])
        return made(), sum(a[a.index('--crate-name') + 1] in kinds for a in c.argv)
    stock, count = build(False)
    assert count == 4 and {Path(p).suffix for p in stock} == {'.a', '.so', '.rlib'}, stock
    assert build() == (stock, 4)
    assert build() == (stock, 0), c.local()
    # The Rust library below them, then C code that only a linker or an archive reads.
    for path, a, b in ((c.ws / 'grain/src/lib.rs', '40', '41'), (c.ws / 'seed/c.c', 'return 2', 'return 3')):
        path.write_text(path.read_text().replace(a, b))
        want = build(False)
        assert want[0] != stock and build() == want, ('wrong restore', path, c.local())
        assert build() == (want[0], 0), c.local()
        stock = want[0]
    # The library itself is used, not only compared.
    script = 'import ctypes, sys; print(ctypes.CDLL(sys.argv[1]).only_shared_answer())'
    shared = c.target / 'debug/libonly_shared.so'
    got = subprocess.run([sys.executable, '-I', '-c', script, shared], capture_output=True, text=True, check=True)
    assert got.stdout == '44\n', got
    # A test with its own main. Cargo passes no crate type for it.
    top = c.ws / 'all'
    write(top / 'Cargo.toml', (top / 'Cargo.toml').read_text() + '\n[[test]]\nname="plain"\nharness=false\n')
    for value, rc in ((44, 0), (45, 101)):
        write(top / 'tests/plain.rs', f'fn main() {{assert_eq!(all::all_answer(), {value})}}\n')
        for compiled in (1, 0):
            c.run(args=['-p', 'all', '--test', 'plain'], rc=rc)
            assert [a[a.index('--crate-name') + 1] for a in c.argv].count('plain') == compiled, c.local()
    print(f'libraries: passed; {c.count} cargo runs')


def debug_info(way):
    """Debug info in files of its own, which must come back with what refers to it."""
    def make(ws, n):
        write(ws / 'Cargo.toml', f'[workspace]\nresolver="2"\nmembers=["lower","all"]\n[profile.dev]\nsplit-debuginfo="{way}"\n')
        package(ws / 'lower', 'lower')
        write(ws / 'lower/src/lib.rs', 'pub fn word()->i32 {40}\n')
        package(ws / 'all', 'all', '[lib]\ncrate-type=["lib","cdylib"]\n[dependencies]\nlower={path="../lower"}')
        write(ws / 'all/src/lib.rs', '#[no_mangle] pub extern "C" fn answer()->i32 {lower::word()}\n')
        write(ws / 'all/src/main.rs', 'fn main() {std::process::exit(all::answer())}\n')
    c = Case('debug-' + way, make, dict(app='all'))

    def build(on=True, **extra):
        c.run(on, command='build', args=['--workspace'], **extra)
        files = {str(p.relative_to(c.target)): hashlib.sha256(p.read_bytes()).hexdigest()
                 for p in c.target.rglob('*') if p.suffix in ('.dwo', '.dwp', '.so', '.rlib') or p.name == 'all' and p.is_file()}
        return files, sum('--out-dir' in a for a in c.argv)
    stock, count = build(False)
    assert any(p.endswith('.dwo' if way == 'unpacked' else '.dwp') for p in stock), stock
    assert build() == (stock, count) and build() == (stock, 0), c.local()
    source = c.ws / 'lower/src/lib.rs'
    source.write_text('pub fn word()->i32 {41}\npub fn other()->i32 {1}\n')
    want = build(False)[0]
    assert want != stock and build() == (want, count) and build() == (want, 0), c.local()
    # Files of an earlier build in a kept target are not taken for this one's.
    source.write_text('pub fn word()->i32 {42}\n')
    fresh = build(False)[0]
    source.write_text('pub fn word()->i32 {41}\npub fn other()->i32 {1}\n')
    build(False)
    source.write_text('pub fn word()->i32 {42}\n')
    build(keep=True)
    assert build() == (fresh, 0), c.local()
    # A shared store, then a new machine with a local one too, then that one alone.
    near = str(c.root / 'near')
    assert build(KIRI_LOCAL_STORE=near) == (fresh, 0), c.local()
    assert build(KIRI_LOCAL_STORE=near, KIRI_STORE_URL='') == (fresh, 0), c.local()
    # Kept incremental state: rustc reuses the code of the other modules. The names then
    # have a part that differs in every build, so compare them without it.
    units = lambda files: {re.sub(r'\.\w+\.rcgu', '', p) for p in files if '/incremental/' not in p}
    source.write_text('pub mod a {pub fn one()->i32 {1}}\npub mod b {pub fn two()->i32 {2}}\npub fn word()->i32 {42}\n')
    first, second = source.read_text(), source.read_text().replace('{2}', '{3}')
    seen = []
    for on in (False, True):
        for keep, text in ((False, first), (True, second)):
            source.write_text(text)
            seen.append(units(build(on, keep=keep, CARGO_INCREMENTAL='1')[0]))
    files, compiled = build(CARGO_INCREMENTAL='1')
    assert not compiled and units(files) == seen[1] == seen[3], (units(files) ^ seen[1], c.local())
    named = {Path(os.fsdecode(n)) for p in (c.target / 'debug').glob('*all*') if p.is_file()
             for n in re.findall(rb'/[^\0]*?\.dwo(?=\0)', p.read_bytes())}
    missing = [n for n in named if not n.exists()]
    assert way == 'packed' or named and not missing, missing
    # Nothing of earlier compiles comes with it, unless reused code still names it.
    outputs = b''.join(p.read_bytes() for p in c.target.rglob('*all*') if p.is_file() and p.suffix in ('', '.so'))
    outputs += b''.join(p.read_bytes() for p in c.target.rglob('*.rlib'))
    extra = [p.name for p in c.target.rglob('*.dwo') if 'incremental' not in p.parts and p.name.encode() not in outputs]
    assert not extra, extra
    print(f'debug info, {way}: passed; {c.count} cargo runs')


ROLES = ('words', 'native', 'macro', 'generated', 'app')
cases = dict(
    first=lambda: control('first', many, {r: r + '_a' for r in ROLES}),
    renamed=lambda: control('renamed', many, dict(zip(ROLES, ('oak', 'elm', 'ash', 'fir', 'yew')))),
    unrelated=lambda: control('unrelated', single, dict(app='report', words='unit', macro='shape')),
    harnesses=lambda: executables('harnesses', dict(leaf='leaf_a', middle='middle_a', app='app_a', alone='alone_a')),
    harnesses_renamed=lambda: executables('harnesses-renamed', dict(leaf='oak', middle='elm', app='ash', alone='fir')),
    metadata=separate_metadata,
    libraries=libraries,
    packed=lambda: debug_info('packed'),
    unpacked=lambda: debug_info('unpacked'))
try:
    for case in sys.argv[3:] or cases:
        cases[case]()
except BaseException:
    print('kept', top, file=sys.stderr)
    raise
shutil.rmtree(top)
