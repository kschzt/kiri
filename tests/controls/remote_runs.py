#!/usr/bin/env python3
"""Build a small workspace on a REAPI service and compare it with plain Cargo.

    remote_runs.py WORKER SDK_BIN reapi+unix:///SOCKET INSTANCE

Every compile and build script must run remotely and be restored by a local build. Where the service
lets a command run at the client's paths, the results have the bytes of a plain build;
elsewhere links and build scripts run here. SDK_BIN holds the real rustc and cargo of one toolchain. The
service needs none, and no C toolchain either.
"""
import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from pathlib import Path

worker, sdk = (Path(p).resolve(strict=True) for p in sys.argv[1:3])
url, instance = sys.argv[3:5]
SCRIPTS = {'generated', 'native', 'after'}
LOCAL_SCRIPTS = {'tokened', 'asks', 'writes'}
LIBRARIES = {'plain', 'exports', 'expands', 'generated', 'placed', 'outside', 'assembled',
             'native', 'after', 'tokened', 'asks', 'writes', 'traces', 'away', 'relays'}
TOKEN = uuid.uuid4().hex
LINKS = {'derives', 'app', 'build_script_build'}

# Whoever uses this library compiles parts of it, with the names of its source files.
TRACES = (
    'pub fn pick<T: Copy + std::fmt::Debug>(v: &[T], i: usize) -> T {\n'
    '    assert!(i < 9, "no item {i} in {v:?}");\n    v[i]\n}\n'
    '#[inline(always)]\npub fn inlined(x: Option<u8>) -> u8 { x.expect("inlined") }\n'
    '#[track_caller]\npub fn caller() -> String { std::panic::Location::caller().to_string() }\n'
    '#[macro_export]\nmacro_rules! here { () => { concat!(file!(), ":", line!()) }; }\n'
    'pub fn within<T>(_: T) -> (&\'static str, String) { (here!(), caller()) }\n'
)
USES = (
    '    let say = |f: fn()| assert!(std::panic::catch_unwind(f).is_err());\n'
    '    say(|| { LIB::pick(&[1u8], 9); });\n    say(|| { LIB::pick(&[2u16], 1); });\n'
    '    say(|| { LIB::inlined(None); });\n'
    '    println!("{} {} {:?}", LIB::caller(), LIB::here!(), LIB::within(1u32));\n'
)
USES = USES.replace('LIB', 'traces') + USES.replace('LIB', 'away')

FILES = {
    'traces/src/lib.rs': TRACES,
    # Outside the workspace, so that Cargo names its sources by absolute paths.
    '../away/src/lib.rs': TRACES,
    'relays/src/lib.rs': 'pub fn relay() {\n' + USES + '}\n',
    'Cargo.toml': '[workspace]\nresolver = "2"\nmembers = ["*"]\nexclude = ["target", "data"]\n',
    'plain/src/lib.rs': 'mod part;\npub fn plain() -> i32 { part::X }\nfn unused() {}\n',
    'plain/src/part.rs': 'pub const X: i32 = 1;\n',
    # rustc opens this source again when another crate expands the macro: it looks up
    # where the parts of the format string are. Without the file the bytes differ.
    'exports/src/lib.rs': (
        '#[macro_export]\nmacro_rules! make {\n    ($n:ident) => {\n'
        '        pub struct $n(pub i32);\n        impl $n {\n'
        '            pub fn get(&self) -> i32 { self.0 }\n'
        '            pub fn show(&self) -> String { format!("made {}", self.0) }\n        }\n    };\n}\n'
    ),
    'expands/src/lib.rs': 'exports::make!(Made);\npub fn expanded() -> i32 { Made(2).get() }\n',
    'generated/build.rs': (
        'fn main() {\n    let out = std::env::var("OUT_DIR").unwrap();\n'
        '    std::fs::write(out + "/g.rs", "pub const G: i32 = 3;").unwrap();\n'
        '    println!("cargo::rerun-if-changed=build.rs");\n}\n'
    ),
    'generated/src/lib.rs': 'include!(concat!(env!("OUT_DIR"), "/g.rs"));\n',
    'placed/src/lib.rs': 'pub fn place() -> &\'static str { env!("CARGO_MANIFEST_DIR") }\n',
    'note.txt': 'note',
    'outside/src/lib.rs': 'pub const NOTE: &str = include_str!("../../note.txt");\n',
    # Only the assembler knows of this file; its message is all that names it.
    'assembled/src/lib.rs': (
        'std::arch::global_asm!(".globl kiri_note", "kiri_note: .incbin \\"note.txt\\"", ".balign 4");\n'
        'extern "C" {\n    static kiri_note: u8;\n}\n'
        'pub fn first() -> u8 { unsafe { kiri_note } }\n'
    ),
    # It goes on without what it does not find, and says what it saw.
    'native/build.rs': (
        'use std::{env, fs, os::unix::fs::symlink, path::Path, process::Command};\n'
        'fn main() {\n    let out = env::var("OUT_DIR").unwrap();\n    let out = Path::new(&out);\n'
        '    let has = |p: &str| fs::read_to_string(p).map_or(0, |t| t.len());\n'
        '    let mut data: Vec<_> = fs::read_dir("../data").into_iter().flatten()\n'
        '        .map(|e| e.unwrap().file_name().into_string().unwrap()).collect();\n    data.sort();\n'
        '    println!("cargo::warning=saw {data:?} {} {} {} {}", has("../data/b"), has("../linked"),\n'
        '        has("/etc/os-release"), Path::new("../data/empty").is_dir());\n'
        '    let gone = Command::new("no-such-tool").output().is_err();\n'
        '    let rustc = Command::new(env::var("RUSTC").unwrap()).arg("-vV").output().unwrap();\n'
        '    println!("cargo::warning=ran {gone} {}", rustc.stdout.len());\n'
        '    let run = |c: &mut Command| assert!(c.status().unwrap().success());\n'
        '    run(Command::new("cc").args(["-O1", "-c", "n.c", "-o"]).arg(out.join("sc_n.o")));\n'
        '    run(Command::new("ar").arg("crs").arg(out.join("libsc_n.a")).arg(out.join("sc_n.o")));\n'
        '    run(Command::new("cc").args(["main.c", "-o"]).arg(out.join("sc_tool")));\n'
        '    run(&mut Command::new(out.join("sc_tool")));\n'
        '    symlink("sc_tool", out.join("sc_link")).unwrap();\n    fs::create_dir(out.join("sc_dir")).unwrap();\n'
        '    println!("cargo::metadata=made={}", out.display());\n'
        '    println!("cargo::rustc-link-search=native={}", out.display());\n'
        '    println!("cargo::rustc-link-lib=static=sc_n");\n    println!("cargo::rerun-if-changed=build.rs");\n}\n'
    ),
    'native/n.c': '#include <stdio.h>\n#include <math.h>\n#include "n.h"\nint sc_n(void) { return N + (int)sizeof(FILE *); }\n',
    'native/n.h': '#define N 40\n',
    'native/main.c': '#include <stdlib.h>\nint main(void) { return EXIT_SUCCESS; }\n',
    'native/src/lib.rs': 'extern "C" {\n    fn sc_n() -> i32;\n}\npub fn n() -> i32 { unsafe { sc_n() } }\n',
    'data/a': 'a', 'data/b': 'bb', 'data/empty/x/y': '',
    'after/build.rs': (
        'use std::{env, fs, path::Path, process::Command};\n'
        'fn main() {\n    let made = env::var("DEP_SC_N_MADE").unwrap();\n    let made = Path::new(&made);\n'
        '    assert!(Command::new(made.join("sc_link")).status().unwrap().success());\n'
        '    let out = env::var("OUT_DIR").unwrap();\n'
        '    fs::copy(made.join("sc_n.o"), Path::new(&out).join("sc_copy")).unwrap();\n'
        '    println!("cargo::warning=dir {}", made.join("sc_dir").is_dir());\n'
        '    println!("cargo::rerun-if-changed=build.rs");\n}\n'
    ),
    'after/src/lib.rs': 'pub fn after() {}\n',
    'tokened/build.rs': (
        'fn main() {\n    println!("cargo::warning=token {}", std::env::var("SC_TOKEN").is_ok());\n'
        '    println!("cargo::rerun-if-env-changed=SC_TOKEN");\n}\n'
    ),
    'tokened/src/lib.rs': 'pub fn tokened() {}\n',
    'asks/build.rs': (
        'fn main() {\n    println!("cargo::warning=asked {}", std::env::var("SC_TOKEN").is_ok());\n'
        '    println!("cargo::rerun-if-changed=build.rs");\n}\n'
    ),
    'asks/src/lib.rs': 'pub fn asks() {}\n',
    'writes/build.rs': (
        'fn main() {\n    std::fs::write("made.txt", "made").unwrap();\n'
        '    println!("cargo::rerun-if-changed=build.rs");\n}\n'
    ),
    'writes/src/lib.rs': 'pub fn writes() {}\n',
    'derives/src/lib.rs': (
        '#[proc_macro]\npub fn five(_: proc_macro::TokenStream) -> proc_macro::TokenStream {\n'
        '    "5".parse().unwrap()\n}\n'
    ),
    # libm is no part of what rustc links by itself on every target.
    'app/src/main.rs': (
        '#[link(name = "m")]\nextern "C" {\n    fn cbrt(x: f64) -> f64;\n}\n'
        'fn main() {\n    println!("{} {} {} {} {} {} {} {} {}", plain::plain(), expands::expanded(),\n'
        '        generated::G, placed::place(), outside::NOTE, derives::five!(),\n'
        '        unsafe { cbrt(27.0) }, assembled::first(), native::n());\n'
        '    std::panic::set_hook(Box::new(|i| println!("{i}")));\n    relays::relay();\n' + USES + '}\n'
    ),
}
DEPENDS = {
    'plain': [], 'exports': [], 'expands': ['exports'], 'generated': [], 'placed': [],
    'outside': [], 'derives': [], 'assembled': [],
    'native': [], 'after': ['native'], 'tokened': [], 'asks': [], 'writes': [],
    'app': ['plain', 'expands', 'generated', 'placed', 'outside', 'derives', 'assembled',
            'native', 'after', 'tokened', 'asks', 'writes', 'traces', '../away', 'relays'],
    'traces': [], '../away': [], 'relays': ['traces', '../away'],
}


class Workspace:
    def __init__(self, top):
        self.top, self.root = top, top / 'ws'
        # New contents, so that nothing of an earlier run is in the store.
        fresh = f'// {uuid.uuid4()}\n'
        for name, text in FILES.items():
            self.write(name, text + (fresh if name.endswith('.rs') else ''))
        for name, deps in DEPENDS.items():
            deps = ''.join(f'{Path(d).name} = {{ path = "../{d}" }}\n' for d in deps)
            self.write(f'{name}/Cargo.toml', f'[package]\nname = "{Path(name).name}"\nversion = "0.1.0"\n'
                       f'edition = "2021"\n'
                       + ('links = "sc_n"\n' if name == 'native' else '') + f'[dependencies]\n{deps}'
                       + ('[lib]\nproc-macro = true\n' if name == 'derives' else ''))
        (self.root / 'linked').symlink_to('data/a')
        time.sleep(2.1)

    def write(self, name, text):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def meddle(self, built):
        """Older Cargo has all crates in one directory, where others are still being written."""
        other = self.root / 'target/debug/deps/libother-0000000000000000.rlib'
        while not built.wait(0.001):
            if other.parent.is_dir():
                other.write_bytes(os.urandom(100_000))
        other.unlink(missing_ok=True)

    def build(self, remote=None, only=(), incremental=False, split='off', what=('build',)):
        """Build from an empty target: exit status, messages, library digests, events."""
        subprocess.run(['rm', '-rf', self.root / 'target'], check=True)
        (self.root / 'writes/made.txt').unlink(missing_ok=True)
        events = self.top / 'events'
        events.unlink(missing_ok=True)
        env = {'PATH': f'{sdk}:/usr/bin:/bin', 'HOME': str(self.top), 'LC_ALL': 'C',
               'CARGO_HOME': str(self.top / 'cargo'), 'TMPDIR': str(self.top),
               'RUSTC': str(sdk / 'rustc'), 'CARGO_INCREMENTAL': str(int(incremental)),
               'CARGO_PROFILE_DEV_SPLIT_DEBUGINFO': split, 'SC_TOKEN': TOKEN}
        if remote is not None:
            env |= {'RUSTC_WRAPPER': str(worker), 'KIRI_STORE_URL': url, 'KIRI_STORE_INSTANCE': instance,
                    'KIRI_NATIVE_METRICS': str(events), 'KIRI_REMOTE': 'on' if remote else 'off'}
        built = threading.Event()
        writer = threading.Thread(target=self.meddle, args=(built,))
        writer.start()
        done = subprocess.run([sdk / 'cargo', *what, '--offline', *only], cwd=self.root, env=env,
                              capture_output=True, text=True)
        built.set()
        writer.join()
        time.sleep(3)  # Results are stored after Cargo has moved on.
        noise = r'\s*(Compiling|Finished|Locking) |warning: build failed, waiting'
        messages = [l for l in done.stderr.splitlines() if not re.match(noise, l)]
        digests = {}
        for f in sorted((self.root / 'target').rglob('*')):
            # Kiri runs a build script from beside its launcher.
            real = f.with_name('build_script_build.program')
            real = real if f.name.startswith('build') and real.exists() else f
            if f.is_file() and (f.suffix in ('.rlib', '.rmeta', '.so', '.dwo', '.dwp') or 'sc_' in f.name or
                                f.suffix == '' and real.read_bytes()[:4] == b'\x7fELF'):
                digests[f.name] = hashlib.sha256(real.read_bytes()).hexdigest()
        rows = [json.loads(l) for l in events.read_text().splitlines()] if events.exists() else []
        return done.returncode, sorted(messages), digests, rows


def crates(rows, phase):
    return {r['crate'] for r in rows if r.get('phase') == phase}


def scripts(rows, phase):
    return {r['package'] for r in rows if r.get('phase') == phase}


def reasons(rows):
    return [(r.get('crate') or r.get('package'), r['reason']) for r in rows if r.get('reason')]


def output(ws):
    app = ws.root / 'target/debug/app'
    return subprocess.run([app], capture_output=True, text=True, check=True).stdout


with tempfile.TemporaryDirectory(dir=os.environ.get('TMPDIR')) as top:
    ws = Workspace(Path(top).resolve())
    code, messages, plain, _ = ws.build()
    assert code == 0, messages
    said = output(ws)
    assert said.count('panicked at') == 12 and str(ws.top / 'away/src/lib.rs') in said, said

    code, remote_messages, remote, rows = ws.build(remote=True)
    assert code == 0, remote_messages
    assert remote_messages == messages, remote_messages
    assert output(ws) == said
    same_paths = all(r['same_paths'] for r in rows if r.get('phase') == 'library_remote')
    expected = LIBRARIES | (LINKS if same_paths else set())
    got = crates(rows, 'library_remote')
    assert got == expected, (got ^ expected, reasons(rows))
    ran = SCRIPTS if same_paths else set()
    assert scripts(rows, 'script_remote') == ran, reasons(rows)
    if same_paths:
        assert scripts(rows, 'script_remote_declined') == LOCAL_SCRIPTS, reasons(rows)
    runs = {r['package']: r['rounds'] for r in rows if r.get('phase') == 'script_remote'}
    differ = sorted(n for n in plain | remote if plain.get(n) != remote.get(n))
    if same_paths:
        assert not differ, f'other bytes than plain Cargo: {differ}'
    # At other paths a library has another crate hash, but whatever is made from it is the same.
    made = [n for n in differ if not n.endswith(('.rlib', '.rmeta'))]
    assert not made, f'other bytes than plain Cargo: {made}'

    code, local_messages, local, rows = ws.build(remote=False)
    assert code == 0 and crates(rows, 'library_hit') == LIBRARIES | LINKS, reasons(rows)
    assert scripts(rows, 'script_hit') >= SCRIPTS, reasons(rows)
    assert local == remote and local_messages == messages and output(ws) == said

    # An error in a macro of a dependency quotes the source of that dependency.
    ws.write('expands/src/lib.rs', 'exports::make!(Made);\npub fn expanded() -> u8 { Made("x").get() }\n')
    time.sleep(2.1)
    # Alone: how far the others get before Cargo stops differs each time.
    only = ('-p', 'expands')
    code, messages, _, _ = ws.build(only=only)
    assert code != 0
    code, remote_messages, _, rows = ws.build(remote=True, only=only)
    assert code != 0 and remote_messages == messages, remote_messages
    # An error counts only when the compiler on this machine reports it too.
    assert 'expands' in crates(rows, 'library_remote_declined'), reasons(rows)

    # A macro reads a file that nothing names, and its own words say that it is missing.
    ws.write('expands/src/lib.rs', 'exports::make!(Made);\npub fn expanded() -> i32 { Made(4).get() }\n')
    ws.write('hidden.txt', '6')
    ws.write('derives/src/lib.rs', (
        '#[proc_macro]\npub fn five(_: proc_macro::TokenStream) -> proc_macro::TokenStream {\n'
        '    std::fs::read_to_string("hidden.txt").expect("prepare first").parse().unwrap()\n}\n'))
    time.sleep(2.1)
    code, remote_messages, _, rows = ws.build(remote=True)
    assert code == 0 and ' 6 ' in output(ws), (remote_messages, reasons(rows))
    assert 'app' in crates(rows, 'library_remote_declined') or not same_paths, reasons(rows)

    # Debug information in files of its own.
    for split, suffix in (('unpacked', '.dwo'), ('packed', '.dwp')):
        code, messages, plain, _ = ws.build(split=split)
        assert code == 0 and any(n.endswith(suffix) for n in plain), (messages, sorted(plain))
        code, messages, split_remote, rows = ws.build(remote=True, split=split)
        assert code == 0 and 'plain' in crates(rows, 'library_remote'), (messages, reasons(rows))
        differ = sorted(n for n in plain | split_remote if plain.get(n) != split_remote.get(n))
        if not same_paths:
            differ = [n for n in differ if not n.endswith(('.rlib', '.rmeta'))]
        assert not differ, (split, differ, reasons(rows))
        code, messages, local, rows = ws.build(remote=False, split=split)
        assert code == 0 and local == split_remote, (messages, reasons(rows))
        assert 'plain' in crates(rows, 'library_hit'), reasons(rows)

    # Clippy, with a setting that decides what it reports.
    ws.write('derives/src/lib.rs', FILES['derives/src/lib.rs'])
    ws.write('clippy.toml', 'too-many-arguments-threshold = 2\n')
    ws.write('plain/src/part.rs', f'// {uuid.uuid4()}\npub const X: i32 = 1;\n'
             'pub fn three(a: i32, b: i32, c: i32) -> bool {\n    return a + b == c;\n}\n')
    time.sleep(2.1)
    lint = ('--', '-Aclippy::needless_return')
    code, messages, _, _ = ws.build(what=('clippy',), only=lint)
    assert code == 0 and 'too many arguments (3/2)' in '\n'.join(messages), messages
    assert 'needless_return' not in '\n'.join(messages), messages
    code, remote_messages, _, rows = ws.build(remote=True, what=('clippy',), only=lint)
    assert code == 0 and remote_messages == messages, (remote_messages, messages)
    checked = crates(rows, 'library_remote')
    assert checked >= {'plain', 'expands', 'app'}, reasons(rows)
    code, local_messages, _, rows = ws.build(remote=False, what=('clippy',), only=lint)
    assert code == 0 and local_messages == messages, local_messages
    assert crates(rows, 'library_hit') >= checked, reasons(rows)

    # Stored state is for compiles that run here: it does not keep one from a worker.
    code, messages, _, rows = ws.build(remote=False, incremental=True)
    assert code == 0 and any(r.get('phase') == 'state_stored' for r in rows), (messages, reasons(rows))
    ws.write('plain/src/part.rs', f'pub const X: i32 = 7; // {uuid.uuid4()}\n')
    time.sleep(2.1)
    code, messages, _, rows = ws.build(remote=True, incremental=True)
    assert code == 0 and output(ws).startswith('7 '), messages
    assert 'plain' in crates(rows, 'library_remote'), reasons(rows)
    # A compile that did run here may have loaded some.
    declined = crates(rows, 'library_remote_declined') | scripts(rows, 'script_remote_declined')
    loaded = [r for r in rows if r.get('phase') == 'state_loaded']
    assert len(loaded) <= len(declined), (loaded, reasons(rows))

print(f'remote runs: {len(expected)} compiles and {len(ran)} build scripts ({runs}) run remotely and restored locally,',
      'bytes equal plain Cargo' if same_paths else f'at other paths, {len(differ)} files differ')
