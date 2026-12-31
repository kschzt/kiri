"""Proc macros, build-script programs, binaries and test harnesses in combined runner mode, on Linux or macOS with a C compiler:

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

sys.path.insert(0, str(Path(__file__).resolve().parent))
from machine import *

worker, sdk = (Path(a).resolve(strict=True) for a in sys.argv[1:3])
# `kiri` starts Cargo itself; any other name is only the compiler wrapper.
front = worker if worker.name == 'kiri' else sdk / 'cargo'
top = Path(tempfile.mkdtemp(prefix='host-links.', dir=TEMPORARY)).resolve()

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
    assert!(Command::new("ar").env("ZERO_AR_DATE", "1").args(["CRS"]).arg(format!("{out}/libcontrolc.a")).arg(format!("{out}/c.o")).status().unwrap().success());
    println!("cargo::rerun-if-changed=c.c");
    println!("cargo::rustc-link-search=native={out}");
    println!("cargo::rustc-link-lib=static:-bundle=controlc");
}
'''.replace('CRS', CRS)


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
        empty_own_store(self.root)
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
        deadline = time.time() + 120
        while running((f'KIRI_RUN_ID={self.count}', f'HOME={self.root}')):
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
    static_library(where / 'libcontrolprobe.a', 'p.o', cwd=where.parent)


def searches(probe):
    """Every way to have the linker search `early` before `late`. Only `late` has the library."""
    late, early = probe / 'late', probe / 'early'
    library(late, 1)
    whole = '-Clink-arg=-Wl,--no-gc-sections,--whole-archive,-lcontrolprobe,--no-whole-archive'
    if MAC:
        whole = '-Clink-arg=-Wl,-all_load,-lcontrolprobe'
    forms = {'LIBRARY_PATH': '', '-L': '-Clink-arg=-L{}', '-L in two arguments': '-Clink-arg=-L -Clink-arg={}',
             '-L for the linker': '-Clink-arg=-Wl,-L,{}', '-B': '-Clink-arg=-B{}'}
    if MAC:
        # Its linker takes the folder in the same argument, and -B is only for programs.
        del forms['-B']
        forms['-L for the linker'] = '-Clink-arg=-Wl,-L{}'
    for form, flag in forms.items():
        shutil.rmtree(early, ignore_errors=True)
        early.mkdir()
        extra = dict(RUSTFLAGS=' '.join([flag.format(early), flag.format(late), whole]))
        if not flag:
            extra['LIBRARY_PATH'] = f'{early}:{late}'
        yield form, extra


def system_linux(c):
    """Changes to what every program is linked with."""
    crt = c.root / 'crt'
    crt.mkdir()
    found = subprocess.run(['cc', '-print-file-name=crti.o'], capture_output=True, text=True, check=True).stdout.strip()

    def runtime(data):
        (c.root / 'data').write_text(data)
        subprocess.run(['objcopy', '--add-section', f'.control={c.root}/data', '--set-section-flags', '.control=alloc,readonly', found, str(crt / 'crti.o')], check=True)
    flag = f'-Clink-arg=-B{crt}'
    yield 'C runtime directory', lambda: runtime('one!'), dict(RUSTFLAGS=flag)
    yield 'C runtime object', lambda: runtime('two!'), dict(RUSTFLAGS=flag)


def system_mac(c):
    """The same: the version for which programs are built, and the system libraries."""
    yield 'deployment target', lambda: None, dict(MACOSX_DEPLOYMENT_TARGET='13.0')
    real = Path(subprocess.run(['xcrun', '--show-sdk-path'], capture_output=True, text=True, check=True).stdout.strip())
    copy = c.root / 'sdk/MacOSX.sdk'
    copy.mkdir(parents=True)
    for p in real.iterdir():
        (copy / p.name).symlink_to(p)
    settings = copy / 'SDKSettings.json'
    text = settings.read_text()
    settings.unlink()
    settings.write_text(text)
    yield 'system libraries elsewhere', lambda: None, dict(SDKROOT=str(copy))
    version = json.loads(text)['Version']
    yield 'version of the system libraries', lambda: settings.write_text(text.replace(f'"{version}"', '"14.4"')), dict(SDKROOT=str(copy))
    other = Path('/Library/Developer/CommandLineTools')
    if other.is_dir() and other not in real.parents:
        yield 'other developer tools', lambda: None, dict(DEVELOPER_DIR=str(other))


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

    option = [f'-Wl,-headerpad,0x{n}00' for n in (8, 9, 10)] if MAC else [f'-Wl,--build-id={k}' for k in ('none', 'md5', 'uuid -Wl,--build-id=md5')]
    # The linker: its arguments, itself, and the files only it knows about.
    nothing = lambda: None
    changed('linker argument', count, nothing, nothing, RUSTFLAGS=f'-Clink-arg={option[0]}')
    cc = c.root / 'bin/cc'
    script = '#!/bin/sh\nexec /usr/bin/cc "$@"%s\n'
    path = f'{c.root}/bin:' + c.stock['PATH']

    def tool(p, text):
        write(p, text)
        p.chmod(0o755)
    changed('linker found first in PATH', count, lambda: tool(cc, script % ''), nothing, PATH=path)
    changed('contents of that linker', count, lambda: tool(cc, script % f' {option[1]}'), nothing, PATH=path)
    named = c.root / 'other-cc'
    flag = f'-Clinker={named}'
    changed('named linker', count, lambda: tool(named, script % ''), nothing, RUSTFLAGS=flag)
    changed('contents of the named linker', count, lambda: tool(named, script % f' {option[2]}'), nothing, RUSTFLAGS=flag)
    system = system_mac if MAC else system_linux
    for what, change, extra in system(c):
        changed(what, count, change, nothing, **extra)

    # A library of the same name appears in a directory the linker searches earlier.
    probe = c.root / 'probe'

    def preferred():
        early = probe / 'early'
        if MAC:
            write(early / 'p.c', 'int control_probe(void) { return 3; }\n')
            subprocess.run(['cc', '-dynamiclib', 'p.c', '-install_name', str(early / 'libcontrolprobe.dylib'), '-o', 'libcontrolprobe.dylib'], cwd=early, check=True)
        else:
            library(probe / 'elsewhere', 3)
            write(early / 'libcontrolprobe.so', f'GROUP ( {probe}/elsewhere/libcontrolprobe.a )\n')
    for form, extra in searches(probe):
        changed('later directory, ' + form, count, nothing, nothing, **extra)
        changed('earlier directory, ' + form, count, lambda: library(probe / 'early', 2), nothing, **extra)
    changed('shared library instead of an archive' if MAC else 'linker script instead of an archive', count, preferred, nothing, **extra)

    # A linker that cannot list its inputs: an ordinary build, nothing stored.
    tool(cc, '#!/bin/sh\ncase "$*" in *--help*) exit 0;; *--dependency-file*|*-dependency_info*) exit 1;; esac\nexec /usr/bin/cc "$@"\n')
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
                    for p in (c.target / 'debug').rglob('lib*') if p.suffix in ('.a', SHARED, '.rlib')}

    def build(on=True):
        c.run(on, command='build', args=['--workspace'])
        return made(), sum(a[a.index('--crate-name') + 1] in kinds for a in c.argv)
    stock, count = build(False)
    assert count == 4 and {Path(p).suffix for p in stock} == {'.a', SHARED, '.rlib'}, stock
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
    shared = c.target / f'debug/libonly_shared{SHARED}'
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
                 for p in c.target.rglob('*') if p.is_file() and (p.suffix in ('.dwo', '.dwp', '.o', SHARED, '.rlib') or p.name == 'all' or '.dSYM' in str(p))}
        return files, sum('--out-dir' in a for a in c.argv)
    stock, count = build(False)
    apart = dict(unpacked='.rcgu.o', packed='/DWARF/all') if MAC else dict(unpacked='.dwo', packed='.dwp')
    assert any(p.endswith(apart[way]) or apart[way] + '-' in p for p in stock), stock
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
    # On macOS an object file, or a library with the name of its member. A program names the
    # toolchain's too, which are not on this machine.
    pattern = rb'/[^\0]*?(?:\.rcgu\.o|\.rlib)(?=[\0(])' if MAC else rb'/[^\0]*?\.dwo(?=\0)'

    def missing():
        named = {Path(os.fsdecode(n)) for p in (c.target / 'debug').glob('*all*') if p.is_file() and p.suffix != '.rlib'
                 for n in re.findall(pattern, p.read_bytes())}
        named = {n for n in named if c.root in n.parents}
        assert way == 'packed' or named
        return [] if way == 'packed' else [n for n in named if not n.exists()]
    assert not missing(), missing()
    # Nothing of earlier compiles comes with it, unless reused code still names it.
    outputs = b''.join(p.read_bytes() for p in c.target.rglob('*all*') if p.is_file() and p.suffix in ('', SHARED))
    outputs += b''.join(p.read_bytes() for p in c.target.rglob('*.rlib'))
    extra = [p.name for p in c.target.rglob('*.rcgu.o' if MAC else '*.dwo') if 'incremental' not in p.parts and p.name.encode() not in outputs]
    assert not extra, extra
    # Edits on machines that are new each time. Each goes on from the state that the one before
    # left, and code that was reused names a file of the compile that made it, however long ago.
    # The constants make state worth storing.
    # An earlier compile that stood still on a busy machine left some too.
    shutil.rmtree(c.root / 'store')
    source.write_text('pub mod a; pub mod b; pub mod c; pub fn word()->i32 {42}\n' + ''.join(SLOW % (f'LONG{i}', i) for i in range(8)))
    for on in (False, True):
        for n in 'abc':
            write(source.with_name(n + '.rs'), f'pub fn {n}()->i32 {{1}}\n')
        for i, n in enumerate(' bcbc'):
            if i:
                source.with_name(n + '.rs').write_text(f'pub fn {n}()->i32 {{{i + 10}}}\n' + QUICK % ('EDIT', i))
            build(on, keep=not on and i > 0, CARGO_INCREMENTAL='1')
            if on:
                state = {e['phase']: e.get('changed_files') for e in c.events if e.get('crate') == 'lower' and e['phase'].startswith('state')}
                assert set(state) == {'state_loaded' if i else 'state_not_loaded', 'state_stored'} and (not i or state['state_loaded'] == 1), (i, state)
            assert not missing(), ('an edit', on, i, missing())
            if on:
                assert not build(CARGO_INCREMENTAL='1')[1] and not missing(), ('restored', i, missing(), c.local())
    if MAC:
        # What debuggers and backtraces read, from what was restored.
        program = c.target / 'debug/all'
        q = subprocess.run(['lldb', '-b', '-o', 'image lookup -vn all::main', program], capture_output=True, text=True, check=True)
        assert 'main.rs:1' in q.stdout and 'warning' not in q.stderr, (q.stdout, q.stderr)
    print(f'debug info, {way}: passed; {c.count} cargo runs')


def default_debug_info():
    """rustc's own choice for debug info that Cargo does not know of: a .dSYM on macOS."""
    def make(ws, n):
        package(ws, 'all', '[workspace]\n')
        write(ws / 'src/main.rs', 'fn main() {}\n')
    c = Case('debug-default', make, dict(app='all'))

    def build(on=True):
        c.run(on, command='build', args=['--release'], RUSTFLAGS='-g')
        return {str(p.relative_to(c.target)): hashlib.sha256(p.read_bytes()).hexdigest() for p in c.target.rglob('*')
                if p.is_file() and (p.name == 'all' or '.dSYM' in str(p))}
    stock = build(False)
    assert any('.dSYM' in p for p in stock) == MAC, stock
    assert build() == stock and c.links
    got = build()
    assert got == stock and not c.links, ('wrong restore: debug info', set(stock) - set(got), c.local())
    print(f'debug info, default: passed; {c.count} cargo runs')


def edits(name):
    """A program, and a comparison of its builds before and after an edit that Cargo does not see."""
    def make(ws, n):
        package(ws, 'prog', '[workspace]\n')
        write(ws / 'src/main.rs', '#[no_mangle] pub extern "C" fn one()->i32 {1}\n#[no_mangle] pub extern "C" fn two()->i32 {2}\n'
              '#[used] static BOTH: [extern "C" fn()->i32; 2] = [one, two];\nfn main() {}\n')
    c = Case(name, make, dict(app='prog'))
    wrong = []

    def build(on=True, **extra):
        return c.run(on, command='build', args=['--workspace'], **extra)[1]

    def changed(what, first, second, **extra):
        first()
        old = build(**extra)
        assert build(**extra) == old and not c.links, (what, 'not restored', c.local())
        second()
        want = build(False, **extra)
        assert want != old, (what, 'changes nothing')
        if build(**extra) != want:
            wrong.append(what)
        else:
            assert build(**extra) == want and not c.links, (what, c.local())
    return c, build, changed, wrong


def responses():
    """Arguments in files, which the driver or the linker puts in their place."""
    c, _, changed, wrong = edits('responses')
    inner, outer = c.ws / 'inner', c.ws / 'outer'
    linker = '-stack_size {}' if MAC else '--build-id={}'
    driver = '-Wl,' + linker.replace(' ', ',')

    def form(what, argument, text, around=''):
        outer.write_text(around)
        changed(what, lambda: inner.write_text(text.format('0x100000') + '\n'), lambda: inner.write_text(text.format('0x200000') + '\n'),
                RUSTFLAGS=f'-Clink-arg={argument}')
    form('@FILE', f'@{inner}', driver)
    form('@FILE, relative', '@inner', driver)
    form('-Wl,@FILE', f'-Wl,@{inner}', linker)
    form('@OUTER that names @FILE', f'@{outer}', driver, f'@{inner}\n')
    form('@OUTER that names -Wl,@FILE', f'@{outer}', linker, f'"-Wl,@{inner}"\n')
    assert not wrong, ('wrong restores', wrong, c.local())
    print(f'arguments in files: passed; {c.count} cargo runs')


def apple():
    """What only Apple's linkers and clang do."""
    c, build, changed, wrong = edits('apple')

    # The newer linkers do not list these files.
    named, response = c.ws / 'named', c.ws / 'response'
    for option, a, b in (('-exported_symbols_list', '_main\n_one\n', '_main\n_one\n_two\n'), ('-unexported_symbols_list', '_one\n', '_one\n_two\n'),
                         ('-order_file', '_one\n_two\n', '_two\n_one\n'), ('-exported_symbol,_*,-alias_list', '_one _uno\n', '_one _dos\n')):
        changed(option, lambda: named.write_text(a), lambda: named.write_text(b), RUSTFLAGS=f'-Clink-arg=-Wl,{option},{named}')
    changed('relative', lambda: named.write_text('_one\n'), lambda: named.write_text('_one\n_two\n'),
            RUSTFLAGS=' '.join('-Clink-arg=' + a for a in ('-Xlinker', '-unexported_symbols_list', '-Xlinker', 'named')))
    spaced = c.ws / 'a name'
    for what, text, argument in (('in a response file', f'-Wl,-unexported_symbols_list,{named}', f'@{response}'),
                                 ('in one for the linker', f'-unexported_symbols_list {named}', f'-Wl,@{response}'),
                                 ('with a space', f'-Wl,-unexported_symbols_list,"{spaced}"', f'@{response}')):
        response.write_text(text + '\n')
        file = spaced if 'space' in what else named
        changed(what, lambda: file.write_text('_one\n'), lambda: file.write_text('_one\n_two\n'), RUSTFLAGS=f'-Clink-arg={argument}')

    # clang starts ld64.NAME for -fuse-ld=NAME.
    real = subprocess.run(['xcrun', '-f', 'ld'], capture_output=True, text=True, check=True).stdout.strip()
    mine = c.root / 'bin/ld64.mine'

    def linker(more):
        write(mine, f'#!/bin/sh\nexec {real} "$@" {more}\n')
        mine.chmod(0o755)
    changed('-fuse-ld', lambda: linker(''), lambda: linker('-no_uuid'), RUSTFLAGS='-Clink-arg=-fuse-ld=mine', PATH=f'{mine.parent}:' + c.stock['PATH'])

    # /tmp is a link, and the linker lists a program's own objects by the name it was given.
    c.target = Path('/tmp') / f'{top.name}.target'
    try:
        there = dict(CARGO_TARGET_DIR=str(c.target))
        old = build(**there)
        if build(**there) != old or c.links:
            wrong.append(f'not stored below a link: {c.links}')
    finally:
        shutil.rmtree(c.target, ignore_errors=True)
    assert not wrong, ('wrong restores', wrong, c.local())
    print(f'only Apple: passed; {c.count} cargo runs')


def started():
    """The same tests, started in each usual way. rustup's Cargo sets where programs find libraries, the toolchain's own does not."""
    def make(ws, n):
        write(ws / 'Cargo.toml', '[workspace]\nresolver="2"\nmembers=["*"]\nexclude=["target"]\n')
        package(ws / 'sign', 'sign', '[lib]\nproc-macro=true')
        write(ws / 'sign/src/lib.rs', 'use proc_macro::TokenStream;\n#[proc_macro] pub fn one(_: TokenStream)->TokenStream {"1".parse().unwrap()}\n')
        package(ws / 'app', 'app', '[dependencies]\nsign={path="../sign"}')
        write(ws / 'app/src/lib.rs', 'pub fn n()->i32 {sign::one!()}\n#[test] fn inside() {assert_eq!(n(), 1);}\n')
        write(ws / 'app/tests/outside.rs', '#[test] fn outside() {assert_eq!(app::n(), 1);}\n')
    c = Case('started', make, dict(app='app'))
    rustup = shutil.which('rustup')
    assert rustup, 'this case needs rustup'
    # Each Cargo finds its own compiler. A script in between would lose the variable.
    base = {k: v for k, v in c.stock.items() if k != 'RUSTC'}
    managed = dict(PATH=f'{Path(rustup).parent}:/usr/bin:/bin', RUSTUP_TOOLCHAIN=sdk.parent.name,
                   RUSTUP_HOME=os.environ.get('RUSTUP_HOME', str(Path.home() / '.rustup')))
    # Homebrew puts such scripts before rustup's programs. There they are what was found.
    program = Path(rustup).resolve()
    if (program.parent.parent / 'libexec/bin').is_dir():
        program = program.parent.parent / 'libexec/bin/rustup'
    for name in ('rustup', 'cargo', 'rustc', 'rustdoc'):
        proxy, script = c.root / 'proxies' / name, c.root / 'scripts' / name
        proxy.parent.mkdir(exist_ok=True)
        proxy.symlink_to(program)
        write(script, f'#!/bin/bash\nRUSTUP_OVERRIDE_UNIX_FALLBACK_SETTINGS="/none.toml" exec "{proxy}"  "$@"\n')
        script.chmod(0o755)
    cargos = {"rustup's Cargo": managed, "the toolchain's Cargo": dict(PATH=c.stock['PATH']),
              "Homebrew's Cargo": dict(managed, PATH=f'{c.root}/scripts:/usr/bin:/bin'),
              'a toolchain named by its path': dict(managed, RUSTUP_TOOLCHAIN=str(sdk.parent))}
    commands = {'cargo test': (['cargo'], dict(RUSTC_WRAPPER=str(worker)))}
    if worker.name == 'kiri':
        (c.root / 'bin').mkdir()
        (c.root / 'bin/cargo-kiri').symlink_to(worker)
        commands |= {'kiri test': ([worker], {}), 'cargo kiri test': (['cargo', 'kiri'], {})}

    def run(command, cargo, on=True, rc=0, args=(), **extra):
        """From an empty target: the crates that were compiled."""
        shutil.rmtree(c.target, ignore_errors=True)
        empty_own_store(c.root)
        c.count += 1
        events = c.root / f'{c.count}.events'
        (program, *words), more = commands[command]
        env = dict(base, **cargos[cargo], **more, **extra, KIRI='on' if on else 'off', KIRI_RUN_ID=str(c.count),
                   KIRI_STORE_URL=c.on['KIRI_STORE_URL'], KIRI_NATIVE_METRICS=str(events))
        env['PATH'] += f':{c.root}/bin'
        q = c.q = subprocess.run([shutil.which(program, path=env['PATH']), *words, 'test', '--offline', *args], cwd=c.ws, env=env, capture_output=True, text=True)
        assert q.returncode == rc, (command, cargo, q.returncode, q.stdout[-1500:], q.stderr[-3000:])
        c.settle()
        c.events = [json.loads(s) for s in events.read_text().splitlines()] if events.exists() else []
        return sorted(e['crate'] for e in c.events if e.get('phase') == 'library_miss')

    def tests_of(command, cargo, incremental):
        compiled = run(command, cargo, CARGO_INCREMENTAL=incremental)
        assert all(f'test {t} ... ok' in c.q.stdout for t in ('inside', 'outside')), c.q.stdout
        return compiled
    (first, *others), again = [(command, cargo) for command in commands for cargo in cargos], []
    store, filled = c.root / 'store', c.root / 'filled'
    for incremental in '01':
        shutil.rmtree(store, ignore_errors=True)
        assert tests_of(*first, incremental) == ['app', 'app', 'outside', 'sign', 'sign'], c.events
        shutil.copytree(store, filled)
        for way in others:
            # Only what the first way stored.
            shutil.rmtree(store)
            shutil.copytree(filled, store)
            compiled = tests_of(*way, incremental)
            if compiled:
                again.append((*way, f'CARGO_INCREMENTAL={incremental}', compiled))
        shutil.rmtree(filled)
    assert not again, ('compiled again', again)

    # A program of the toolchain strips these, and may not start without the variable. Then
    # rustc only warns. Neither result is the other's.
    stripped = lambda: ('warning: strip' in c.q.stderr, {p.name: hashlib.sha256(p.read_bytes()).hexdigest() for p in c.target.rglob('*')
                        if p.is_file() and p.stat().st_mode & 0o100 and p.suffix in ('', '.dylib')})
    # Here only rustc comes through rustup, which then adds what Cargo did not get. Cargo would
    # pass over rustup if the toolchain had its name.
    (c.root / 'half').mkdir()
    for name in ('rustup', 'rustc'):
        (c.root / 'half' / name).symlink_to(program)
    half = "the toolchain's Cargo with rustup's rustc"
    cargos[half] = dict(managed, PATH=f"{c.root}/half:{c.stock['PATH']}", RUSTUP_TOOLCHAIN=str(sdk.parent))
    for cargo in [*cargos] * 2:
        run('cargo test', cargo, on=False, args=['--release'])
        want = stripped()
        for _ in range(2):
            compiled = run('cargo test', cargo, args=['--release'])
            assert stripped() == want, ('wrong restore', cargo, stripped(), want)
        assert not compiled, (cargo, compiled)

    # The same with a linker that looks at the variable. Only macOS has it in the key.
    if not MAC:
        cc = c.root / 'cc'
        write(cc, f'#!/bin/sh\ncase ":$LD_LIBRARY_PATH:" in *:{sdk.parent}/lib:*) id=0x01;; *) id=0x02;; esac\nexec /usr/bin/cc "$@" -Wl,--build-id=$id\n')
        cc.chmod(0o755)
        job = dict(args=['--release'], RUSTFLAGS=f'-Clinker={cc}')
        run('cargo test', half, on=False, **job)
        want = stripped()
        for _ in range(2):
            compiled = run('cargo test', half, **job)
            assert stripped() == want, ('not what plain Cargo builds', stripped(), want)
        assert not compiled, compiled
        print(f'ways to start: passed; {c.count} cargo runs')
        return

    # A linker that finds a library of its own through the variable.
    probe = c.root / 'probe'
    for value in '12':
        library(probe / value, value)
        write(probe / 'choice.c', f'const char *choice(void) {{ return "-L{probe}/{value}"; }}\n')
        subprocess.run(['cc', '-dynamiclib', 'choice.c', '-install_name', 'libchoice.dylib', '-o', f'{value}/libchoice.dylib'], cwd=probe, check=True)
    write(probe / 'linker.c', """#include <unistd.h>
const char *choice(void);
int main(int n, char **given) {
    char *all[n + 2];
    for (int i = 0; i < n; i++) all[i] = given[i];
    all[n] = (char *)choice();
    all[n + 1] = 0;
    return execv("/usr/bin/cc", all);
}
""")
    subprocess.run(['cc', 'linker.c', '-L1', '-lchoice', '-o', 'linker'], cwd=probe, check=True)
    source = c.ws / 'app/src/lib.rs'
    source.write_text(source.read_text() + '#[link(name="controlprobe")] extern "C" {fn control_probe()->i32;}\n'
                      '#[test] fn probe() {assert_eq!(unsafe {control_probe()}, 1);}\n')
    for value, rc, verdict in ('1', 0, 'ok'), ('2', 101, 'FAILED'):
        job = dict(RUSTFLAGS=f'-Clinker={probe}/linker', DYLD_FALLBACK_LIBRARY_PATH=str(probe / value), args=['--lib', '-p', 'app'], rc=rc)
        for compiled in True, False:
            assert bool(run('cargo test', "the toolchain's Cargo", **job)) == compiled, (value, c.events)
            assert f'probe ... {verdict}' in c.q.stdout, ('wrong restore', value, c.q.stdout)
    print(f'ways to start: passed; {c.count} cargo runs')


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
    unpacked=lambda: debug_info('unpacked'),
    default=default_debug_info,
    responses=responses,
    started=started)
if MAC:
    cases['apple'] = apple
try:
    side_by_side({case: cases[case] for case in sys.argv[3:] or cases})
except BaseException:
    print('kept', top, file=sys.stderr)
    raise
shutil.rmtree(top)
