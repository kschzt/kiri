"""Reuse of build script runs, on Linux or macOS with a C compiler:

    python3 -I script_runs.py WORKER SDK_BIN [--public CARGO_HOME] [--jobs N] [reapi+unix:///SOCKET INSTANCE]

Every generated script appends its package name to a log that nothing else knows,
so a restored run is one that left no line. --public also builds crates from
crates.io, downloaded into CARGO_HOME, and prints the time of each script.
"""
import argparse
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

parser = argparse.ArgumentParser()
parser.add_argument('worker', type=Path)
parser.add_argument('sdk', type=Path)
parser.add_argument('remote', nargs='*')
parser.add_argument('--public', type=Path)
parser.add_argument('--jobs', default='4')
args = parser.parse_intermixed_args()
sdk = args.sdk.resolve(strict=True)
url, instance = args.remote or (None, '')
top = Path(tempfile.mkdtemp(prefix='script-runs.', dir=TEMPORARY)).resolve()
worker = top / 'worker'
shutil.copy2(args.worker.resolve(strict=True), worker)
# `kiri` starts Cargo itself; any other name is only the compiler wrapper.
front = worker if args.worker.name == 'kiri' else sdk / 'cargo'
url = url or f'file://{top}/store'
host = re.search('host: (.*)', subprocess.run([sdk / 'rustc', '-vV'], capture_output=True, text=True).stdout)[1]
other = 'aarch64-unknown-linux-gnu' if host.startswith('x86') else 'x86_64-unknown-linux-gnu'
if MAC:
    other = 'riscv64gc-unknown-linux-gnu'  # The others may well be installed.

LOG = '''use std::{env, fs, io::Write, path::PathBuf, process::Command};
fn main() {
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    fs::OpenOptions::new().append(true).create(true).open("LOGFILE").unwrap()
        .write_all(format!("{}\\n", env::var("CARGO_PKG_NAME").unwrap()).as_bytes()).unwrap();
    let _ = (&out, Command::new("cc"));
    // A Cargo that a script starts also uses the worker.
    assert_eq!(env::var_os("RUSTC_WRAPPER").is_some(), env::var_os("KIRI_STORE_URL").is_some());
'''
NUMBER = 'include!(concat!(env!("OUT_DIR"), "/number.rs"));\n'
# name: (extra manifest lines, script, library)
PACKAGES = {
    'native': ('links="control"\n[features]\nmore=[]\n', '''
    println!("cargo:rerun-if-changed=c");
    println!("cargo:rerun-if-changed=number.h");
    println!("cargo:rerun-if-env-changed=FLAVOR");
    println!("cargo:warning=native ran");
    eprintln!("to stderr");
    let flavor = env::var("FLAVOR").unwrap_or("0".into());
    let object = out.join("n.o");
    for f in fs::read_dir("c").unwrap() {
        let f = f.unwrap().path();
        if !f.ends_with("n.c") { continue; }
        assert!(Command::new("cc").args(["-O1", "-I.", "-c"]).arg(format!("-DFLAVOR={flavor}")).arg(f).arg("-o").arg(&object).status().unwrap().success());
    }
    assert!(Command::new("ar").env("ZERO_AR_DATE", "1").arg("CRS").arg(out.join("libn.a")).arg(object).status().unwrap().success());
    fs::create_dir_all(out.join("include")).unwrap();
    fs::copy("number.h", out.join("include/number.h")).unwrap();
    println!("cargo:include={}", out.join("include").display());
    println!("cargo:flavor={flavor}");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=n");
''', 'extern "C" { fn control_n() -> i32; }\npub fn number() -> i32 { unsafe { control_n() } }\n'),
    'above': ('[dependencies]\nnative={path="../native"}\n', '''
    println!("cargo:rerun-if-changed=build.rs");
    let header = fs::read_to_string(PathBuf::from(env::var("DEP_CONTROL_INCLUDE").unwrap()).join("number.h")).unwrap();
    println!("cargo:rustc-env=HEADERS={}", env::var("DEP_CONTROL_INCLUDE").unwrap());
    let number = header.split_whitespace().last().unwrap();
    fs::write(out.join("number.rs"), format!("pub fn number() -> i32 {{ {number} + {} }}", env::var("DEP_CONTROL_FLAVOR").unwrap())).unwrap();
''', NUMBER),
    'generated': ('', '''
    use std::os::unix::fs::{symlink, PermissionsExt};
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=input");
    let n = fs::read_dir("input").unwrap().count();
    assert!(n < 3, "too many inputs");
    fs::write(out.join("number.rs"), format!("pub fn number() -> i32 {{ {n} }}")).unwrap();
    fs::write(out.join(format!("only-{n}")), "").unwrap();
    fs::create_dir_all(out.join("tools/empty")).unwrap();
    fs::write(out.join("tools/run"), "#!/bin/sh\\n").unwrap();
    fs::set_permissions(out.join("tools/run"), fs::Permissions::from_mode(0o755)).unwrap();
    let _ = (symlink("run", out.join("tools/link")), fs::hard_link(out.join("tools/run"), out.join("again")));
''', NUMBER),
    'flags': ('', '''
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-check-cfg=cfg(seen)");
    let v = Command::new(env::var("RUSTC").unwrap()).arg("-V").output().unwrap();
    if v.stdout.starts_with(b"rustc") { println!("cargo:rustc-cfg=seen"); }
    // A name with hyphens, as the cc crate reads it. A shell may drop it.
    let own = format!("CFLAGS_{}", env::var("TARGET").unwrap());
    println!("cargo:rerun-if-env-changed={own}");
    println!("cargo:rustc-env=OWN={}", env::var(own).unwrap_or_default());
''', 'pub fn number() -> i32 { env!("OWN").len() as i32 + if cfg!(seen) { 1 } else { 0 } }\n'),
    'silent': ('', '''
    fs::write(out.join("number.rs"), format!("pub fn number() -> i32 {{ {} }}", fs::read_to_string("data.txt").unwrap())).unwrap();
''', NUMBER),
    # It declares nothing of the variable, and sees nothing of what notes that it asks.
    'asks': ('', '''
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-env=ASKED={}", env::var("CONTROL_ASKED").unwrap_or_default());
    assert!(!env::vars().any(|(k, _)| k == "LD_PRELOAD" || k == "KIRI_ASKED"));
    let child = Command::new("env").output().unwrap().stdout;
    assert!(!String::from_utf8_lossy(&child).lines().any(|l| l.starts_with("LD_PRELOAD=") || l.starts_with("KIRI_ASKED=")));
''', 'pub fn number() -> i32 { env!("ASKED").len() as i32 }\n'),
    # These cannot be replayed: Cargo runs the first one every time, and the others
    # write a file that a replay would not bring back.
    'always': ('', '    println!("cargo:rerun-if-changed=not-there");\n', 'pub fn number() -> i32 { 0 }\n'),
    'outside': ('', '    println!("cargo:rerun-if-changed=build.rs");\n    fs::write("src/made.rs", format!("// {:?}\\npub const N: i32 = 3;", std::time::SystemTime::now())).unwrap();\n',
                'mod made;\npub fn number() -> i32 { made::N }\n'),
    'beside': ('', '''
    println!("cargo:rerun-if-changed=build.rs");
    let dir = out.join("../../../beside");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("text"), "x").unwrap();
    println!("cargo:rustc-env=BESIDE={}", dir.join("text").display());
''', 'pub fn number() -> i32 { std::fs::read(env!("BESIDE")).unwrap().len() as i32 - 1 }\n'),
}
if MAC:
    # clang builds for another Apple system if a variable says so. The script does not declare it.
    PACKAGES['phone'] = ('', '''
    println!("cargo:rerun-if-changed=build.rs");
    fs::write(out.join("p.c"), "int p;").unwrap();
    assert!(Command::new("cc").arg("-c").arg(out.join("p.c")).arg("-o").arg(out.join("p.o")).status().unwrap().success());
''', 'pub fn number() -> i32 { 0 }\n')
NEVER = {'always', 'outside', 'beside'}
STORED = set(PACKAGES) - NEVER


def write(p, text):
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(text)


class Job:
    """One workspace and target. `run` returns the scripts that really ran."""
    def __init__(self, ws, home):
        self.ws, self.target, self.log = ws, ws / 'target', top / 'ran'
        self.count = 0
        bin = top / 'bin'
        write(bin / 'cc', '#!/bin/sh\nexec /usr/bin/cc "$@"\n')
        (bin / 'cc').chmod(0o755)
        self.stock = dict(PATH=f'{bin}:{sdk}:/usr/bin:/bin', HOME=str(top), CARGO_HOME=str(home), RUSTC=str(sdk / 'rustc'),
                          LC_ALL='C', TMPDIR=str(top / 'tmp'), CARGO_INCREMENTAL='0')
        self.on = dict(RUSTC_WRAPPER=str(worker), KIRI_STORE_URL=url,
                       KIRI_STORE_INSTANCE=instance)
        (top / 'tmp').mkdir(exist_ok=True)

    def run(self, extra=None, rc=0, keep=False, command=('test', '--workspace'), under=()):
        if not keep and self.target.exists():
            shutil.rmtree(self.target)
        self.count += 1
        # The store that `kiri` keeps by itself starts empty each time.
        empty_own_store(top)
        self.log.write_text('')
        events = top / f'{self.ws.name}-{self.count}.events'
        env = dict(self.stock)
        if extra is not None:
            env.update(self.on, KIRI_NATIVE_METRICS=str(events), **extra)
        began = time.monotonic()
        q = subprocess.run([*under, sdk / 'cargo' if extra is None else front, *command, '--offline', '--locked', '-j', args.jobs],
                           cwd=self.ws, env=env, capture_output=True, text=True)
        self.seconds = time.monotonic() - began
        assert rc is None or q.returncode == rc, (self.count, extra, q.returncode, q.stdout[-1500:], q.stderr[-3000:])
        self.q = q
        self.settle()
        self.events = [json.loads(s) for s in events.read_text().splitlines()] if events.exists() else []
        self.hits = {e['crate'] for e in self.events if e.get('phase') == 'library_hit'}
        self.events = [{k: v for k, v in e.items() if k not in ('occurrence', 'argv_cwd_digest')}
                       for e in self.events if e['phase'].startswith('script') or e['phase'] == 'library_store_error']
        ran = self.log.read_text().split()
        assert len(ran) == len(set(ran)), ran
        return set(ran)

    def settle(self):
        """Wait for uploads that go on after Cargo has ended."""
        deadline = time.monotonic() + 120
        while running(program=top):
            assert time.monotonic() < deadline, 'upload does not end'
            time.sleep(0.01)

    def results(self):
        """What every script printed and left, by path."""
        found, scripts = {}, 0
        for d, _, files in os.walk(self.target):
            if 'root-output' not in files:
                continue
            scripts += 1
            for f in ('output', 'stdout', 'stderr'):
                if f in files:
                    found[f'{d}/{f}'] = (Path(d) / f).read_bytes()
            out = Path((Path(d) / 'root-output').read_text())
            for p in out.rglob('*'):
                s = p.lstat()
                what = os.readlink(p) if p.is_symlink() else hashlib.sha256(p.read_bytes()).hexdigest() if p.is_file() else ''
                found[str(p)] = (oct(s.st_mode), s.st_nlink if p.is_file() else 0, what)
        assert scripts
        return found


def generated():
    ws = top / 'ws'
    write(ws / 'Cargo.toml', '[workspace]\nresolver="2"\nmembers=["*"]\nexclude=["target"]\n')
    for name, (extra, script, lib) in PACKAGES.items():
        write(ws / name / 'Cargo.toml', f'[package]\nname="{name}"\nversion="0.1.0"\nedition="2021"\n{extra}')
        write(ws / name / 'build.rs', LOG.replace('LOGFILE', str(top / 'ran')) + script.replace('CRS', CRS) + '}\n')
        write(ws / name / 'src/lib.rs', lib)
    write(ws / 'native/number.h', '#define NUMBER 40\n')
    write(ws / 'native/c/n.c', '#include "number.h"\nint control_n(void) { return NUMBER + FLAVOR; }\n')
    write(ws / 'generated/input/one', '')
    write(ws / 'silent/data.txt', '5')
    write(ws / 'app/Cargo.toml', '[package]\nname="app"\nversion="0.1.0"\nedition="2021"\n[dependencies]\n'
          + ''.join(f'{n}={{path="../{n}"}}\n' for n in PACKAGES))
    write(ws / 'app/src/lib.rs', '#[test] fn verdict() { println!("sum"); assert_eq!(%s, 90); }\n'
          % ' + '.join(f'{n}::number()' for n in PACKAGES))
    j = Job(ws, top / 'home')
    subprocess.run([sdk / 'cargo', 'generate-lockfile', '--offline'], cwd=ws, env=j.stock, check=True, capture_output=True)
    every = set(PACKAGES)

    def edited(path, text, ran, rc=101):
        """With `text` in `path`, exactly the scripts in `ran` run, as in a new target
        without the worker, and the original contents are found again."""
        old = path.read_text() if path.exists() else None
        write(path, text)
        got = j.run({}, rc)
        assert got == ran | NEVER, (path, got)
        got = j.results()
        j.run(None, rc)
        assert j.results() == got
        path.unlink() if old is None else path.write_text(old)
        assert j.run({}) == NEVER

    assert j.run() == every
    stock = j.results()
    assert j.run(dict(KIRI='off')) == every and j.results() == stock and not j.events
    assert j.run({}) == every, j.events
    assert j.results() == stock
    assert {e['package'] for e in j.events if e['phase'] == 'script_published'} == STORED, j.events
    assert 'native ran' in j.q.stderr
    assert j.run({}) == NEVER, j.events
    assert j.results() == stock and 'native ran' in j.q.stderr and 'verdict ... ok' in j.q.stdout
    assert {e['package'] for e in j.events if e['phase'] == 'script_hit'} == STORED

    # Variables that change nothing may differ between jobs.
    assert j.run(dict(LANG='C.UTF-8', LC_ALL='C.UTF-8', RUST_BACKTRACE='1', RUST_LOG='error', RUST_TEST_THREADS='2',
                      CARGO_TERM_COLOR='always', CARGO_BUILD_JOBS='3')) == NEVER and j.results() == stock

    # Inputs that must miss, and nothing else may.
    edited(ws / 'native/c/n.c', '#include "number.h"\nint control_n(void) { return NUMBER + 1 + FLAVOR; }\n', {'native'})
    edited(ws / 'native/c/added.c', '', {'native'}, 0)
    edited(ws / 'generated/input/two', '', {'generated'})
    edited(ws / 'silent/data.txt', '6', {'silent'})
    # The other script's metadata text stays the same; the header it points at changes.
    edited(ws / 'native/number.h', '#define NUMBER 41\n', {'native', 'above'})
    own = f'CFLAGS_{host}'
    asked = [(dict(CONTROL_ASKED='x'), {'asks'})]
    if MAC:
        asked = []
        print('variables that a script does not declare: not tested, only noticed on Linux')
        for version in ('14.0', '16.0'):
            phone, only = dict(IPHONEOS_DEPLOYMENT_TARGET=version), ('build', '-p', 'phone')
            j.run(phone, command=only)
            got = j.results()
            j.run(dict(phone, KIRI='off'), command=only)
            wrong = {p for p, what in j.results().items() if got.get(p) != what}
            assert not wrong, ('wrong restore', version, wrong)
            assert not j.run(phone, command=only)
    for extra, ran in (*asked, (dict(FLAVOR='1'), {'native', 'above'}), ({own: '-O1'}, every), ({own: '-O1 -g'}, every), (dict(CARGO_PROFILE_DEV_OPT_LEVEL='1', CARGO_PROFILE_TEST_OPT_LEVEL='1'), every)):
        rc = 101 if 'FLAVOR' in extra or 'CONTROL_ASKED' in extra or own in extra else 0
        assert j.run(extra, rc) == ran | NEVER, j.events
        got = j.results()
        assert j.run(extra, rc) == NEVER and j.results() == got
        j.run(dict(extra, KIRI='off'), rc)
        assert j.results() == got, extra
    assert 'native' in j.run({}, command=('test', '--workspace', '--features', 'native/more'))
    # The library fails without that target's std; the scripts have run by then.
    q = j.run({}, 101, command=('build', '-p', 'flags', '--target', other))
    assert q == {'flags'}, (q, j.q.stderr)
    cc = top / 'bin/cc'
    old = cc.read_text()
    cc.write_text(old + '# another compiler\n')
    assert j.run({}) == every
    cc.write_text(old)
    assert j.run({}) == NEVER

    # Without the test profile, and with a workspace wrapper.
    for command in (('check', '--workspace'), ('clippy', '--workspace')):
        if command[0] == 'clippy' and not (sdk / 'cargo-clippy').exists():
            print('clippy: not tested, not installed')
            continue
        j.run({}, command=command)
        assert j.run({}, command=command) == NEVER, (command, j.events)

    # A failing script fails every time, like stock Cargo.
    write(ws / 'generated/input/two', '')
    write(ws / 'generated/input/three', '')

    def failure():
        return [s for s in j.q.stderr.splitlines() if 'too many' in s or 'exit status' in s or 'custom build' in s]
    j.run(None, 101)
    want = failure()
    assert len(want) == 3, j.q.stderr
    for _ in range(2):
        assert 'generated' in j.run({}, 101) and failure() == want, j.q.stderr
    for n in ('two', 'three'):
        (ws / 'generated/input' / n).unlink()

    # Inputs that go away or change while the script runs belong to neither state.
    for path in (ws / 'silent/data.txt', ws / 'generated/input/two', ws / 'silent/unread'):
        name = path.relative_to(ws).parts[0]
        write(path, '55' if path.name == 'data.txt' else 'during')
        script = ws / name / 'build.rs'
        old = script.read_text()
        script.write_text(old.rstrip()[:-1] + ('fs::write' if path.name == 'data.txt' else 'fs::remove_file')
                          + f'("{path}"' + (', "5"' if path.name == 'data.txt' else '') + ').unwrap();\n}\n')
        j.run({}, None)
        assert any(e['phase'] == 'script_local' and e['package'] == name for e in j.events), (path, j.events)
        script.write_text(old)
    assert j.run({}) == NEVER and j.results() == stock

    # One target kept across edits. A restored OUT_DIR holds nothing of the last run.
    j.run({})
    write(ws / 'generated/input/two', 'not seen before')
    assert 'generated' in j.run({}, 101, keep=True)
    (ws / 'generated/input/two').unlink()
    os.utime(ws / 'generated/input/one')
    assert 'generated' not in j.run({}, keep=True) and j.results() == stock
    assert j.run({}, keep=True) == {'always'}
    # Everything restored into an empty target is up to date for the next command.
    j.run({})
    j.run({}, keep=True)
    built = set(re.findall('Compiling (\\w+)', j.q.stderr))
    assert built == {'always', 'app'}, j.q.stderr

    # The same target with the worker off, absent, and deleted: scripts still run.
    script = ws / 'generated/build.rs'
    for extra in (dict(KIRI='off'), None, 'deleted', dict(KIRI_STORE_URL=f'reapi+unix://{top}/absent')):
        j.run({})
        if extra == 'deleted':
            worker.rename(top / 'gone')
        env = None if extra == 'deleted' else extra
        os.utime(ws / 'generated/input/one')
        assert 'generated' in j.run(env, keep=True), extra
        # Compiled again over the launcher.
        os.utime(script)
        assert 'generated' in j.run(env, keep=True), extra
        assert j.results() == stock
        if extra == 'deleted':
            (top / 'gone').rename(worker)
        os.utime(script)
        assert 'generated' not in j.run({}, keep=True) and j.results() == stock
    j.run({})
    # The launcher finds the program beside itself.
    moved = top / 'moved'
    j.target.rename(moved)
    j.target = moved
    j.stock['CARGO_TARGET_DIR'] = str(moved)
    os.utime(ws / 'generated/input/one')
    assert 'generated' in j.run({}, keep=True, command=('test', '-p', 'generated'))
    shutil.rmtree(moved)
    j.target = ws / 'target'
    del j.stock['CARGO_TARGET_DIR']

    ways = (['unshare', '-rm'], ['podman', 'unshare', 'unshare', '-m'])
    way = next((w for w in ways if shutil.which(w[0])
                and not subprocess.run([*w, 'true'], capture_output=True).returncode), None)
    # Code for "native" is found again on this processor, and not on another one.
    other_cpu = top / 'cpuinfo'
    if way:
        other_cpu.write_text(Path('/proc/cpuinfo').read_text().replace('fp', 'xx'))
    for extra in ({'CFLAGS': '-O1 -mcpu=native' if MAC else '-O1 -march=native'}, {'RUSTFLAGS': '-Ctarget-cpu=native'}):
        assert j.run(extra) == every and j.run(extra) == NEVER, (extra, j.events)
        assert 'generated' in j.hits
        if way:
            under = [*way, 'sh', '-ec', f'mount --bind {other_cpu} /proc/cpuinfo; exec "$@"', 'sh']
            assert j.run(extra, under=under) == every, (extra, 'reused on another processor')
            assert 'RUSTFLAGS' not in extra or not j.hits, j.hits
        else:
            print('another processor: not tested, needs a mount namespace, which only Linux has')

    # Two jobs at once at the same paths, as in two containers, filling one store.
    twins = []
    for n in 'xy' if way else '':
        shutil.copytree(ws, top / n, symlinks=True, ignore=shutil.ignore_patterns('target'))
        for b in (top / n).glob('*/build.rs'):
            b.write_text(b.read_text() + '// twins\n')
        env = dict(j.stock, **j.on)
        env['HOME'] = os.environ['HOME']
        twins.append(subprocess.Popen(
            [*way, 'sh', '-ec', f'mount --bind {top / n} {ws}; cd {ws}; exec "$@"', 'sh', str(sdk / 'cargo'), 'test', '--workspace', '--offline', '--locked', '-j', args.jobs],
            env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True))
    said = [t.communicate()[0] for t in twins]
    j.settle()
    if not twins:
        print('two jobs at the same paths: not tested, needs a mount namespace, which only Linux has')
    else:
        assert all(t.returncode == 0 and 'verdict ... ok' in s for t, s in zip(twins, said)), said

    # A damaged local store is not used.
    front = dict(KIRI_LOCAL_STORE=str(top / 'front'))
    assert j.run(front) == NEVER and j.run(dict(front, KIRI_STORE_URL='')) == NEVER
    for p in (top / 'front/objects').iterdir():
        p.write_bytes(b'?' * p.stat().st_size)
    assert j.run(dict(front, KIRI_STORE_URL='')) == every and j.results() == stock
    assert j.run(dict(front, KIRI_STORE_URL='')) == NEVER
    print(f'generated: passed; {len(STORED)} scripts restored, {j.count} cargo runs')


CRATES = '''libsqlite3-sys={version="=0.36.0",features=["bundled"]}
ring="=0.17.14"
brotli-sys="=0.3.2"
zstd-sys="2"
libz-sys={version="1.1.23",features=["static"],default-features=false}
libgit2-sys={version="0.18",features=["vendored"],default-features=false}
serde_json="1"
anyhow="1"
'''
CALLS = '''#[test] fn verdict() {
    use std::ffi::CStr;
    unsafe {
        assert!(libgit2_sys::git_libgit2_init() > 0);
        assert!(CStr::from_ptr(libsqlite3_sys::sqlite3_libversion()).to_str().unwrap().starts_with("3."));
        assert!(CStr::from_ptr(libz_sys::zlibVersion()).to_str().unwrap().starts_with("1."));
        assert!(zstd_sys::ZSTD_versionNumber() > 10000 && brotli_sys::BrotliDecoderVersion() > 0);
    }
    assert_eq!(ring::digest::digest(&ring::digest::SHA256, b"x").as_ref()[0], 0x2d);
    assert_eq!(serde_json::json!({"a": 1}).to_string(), r#"{"a":1}"#);
}
'''


def public():
    ws = top / 'public'
    write(ws / 'Cargo.toml', f'[package]\nname="app"\nversion="0.1.0"\nedition="2021"\n[dependencies]\n{CRATES}')
    write(ws / 'src/lib.rs', CALLS)
    j = Job(ws, args.public.resolve())
    for c in ('generate-lockfile', 'fetch'):
        subprocess.run([sdk / 'cargo', c], cwd=ws, env=j.stock, check=True, capture_output=True)
    rows, seconds = {}, []
    for step in ('stock', 'filled', 'restored'):
        j.run(None if step == 'stock' else {}, command=('test',))
        assert 'verdict ... ok' in j.q.stdout
        seconds.append(f'{step} {j.seconds:.1f} s')
        got = j.results()
        stock = got if step == 'stock' else stock
        assert got == stock, sorted(k for k in got.keys() | stock.keys() if got.get(k) != stock.get(k))[:20]
        assert not any(e['phase'] == 'script_local' for e in j.events), j.events
        for e in j.events:
            if e['phase'] in ('script_published', 'script_hit'):
                rows.setdefault(e['package'], {}).update(e)
        assert step != 'restored' or not any(e['phase'] == 'script_miss' for e in j.events)
    print(f'public: passed; {len(rows)} scripts, {len(stock)} results equal; whole cargo test from an empty target: {", ".join(seconds)}')
    print(f'{"script":20}{"run ms":>8}{"restore ms":>12}{"added ms":>10}{"upload ms":>11}')
    for n, e in sorted(rows.items(), key=lambda r: -r[1]['run_ms']):
        print(f'{n:20}{e["run_ms"]:8}{e["ms"]:12}{e["own_ms"]:10}{e["upload_ms"]:11}')


try:
    if not args.remote:
        (top / 'store').mkdir(mode=0o700)
    generated()
    if args.public:
        public()
except BaseException:
    print('kept', top, file=sys.stderr)
    raise
shutil.rmtree(top)
