#!/usr/bin/env python3
"""Build a small workspace on a REAPI service and compare it with plain Cargo.

    remote_runs.py WORKER SDK_BIN grpc://HOST:PORT INSTANCE [URL [FOLDER]]

Every compile and build script must run remotely, make the bytes of a plain build and be restored by
a local build, unless a worker could give another result. URL is a service without workers. FOLDER is where the service
keeps what it receives: no value of a user's variable may be in it. SDK_BIN holds the real rustc
and cargo of one toolchain. The service needs none, and no C toolchain either.
"""
import hashlib
import json
import os
import re
import shutil
import socket
import socketserver
import struct
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from pathlib import Path

worker, sdk = (Path(p).resolve(strict=True) for p in sys.argv[1:3])
url, instance = sys.argv[3:5]
idle, kept_in = sys.argv[5:6], sys.argv[6:7]
SCRIPTS = {'generated', 'native', 'after', 'wonders', 'tokened', 'asks', 'flagged', 'starts', 'becomes'}
LOCAL_SCRIPTS = {'writes', 'machine'}
LIBRARIES = {'plain', 'exports', 'expands', 'generated', 'placed', 'outside', 'assembled',
             'native', 'after', 'tokened', 'asks', 'writes', 'wonders', 'traces', 'away', 'relays',
             'flagged', 'starts', 'machine', 'becomes', 'hears'}
TOKEN = uuid.uuid4().hex
LINKS = {'derives', 'knows', 'runs', 'app', 'build_script_build'}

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
    'Cargo.toml': '[workspace]\nresolver = "2"\nmembers = ["*"]\nexclude = ["target", "data", "odd"]\n',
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
    'asks/src/lib.rs': 'pub const FLAG: Option<&str> = option_env!("SC_FLAG");\n',
    # Asks for a variable that is not set, without a declaration, and starts a tool that
    # only this machine has under this name: a script in front of any other `make`.
    'wonders/build.rs': (
        'fn main() {\n    let made = std::process::Command::new("make").output().unwrap().stdout;\n'
        '    println!("cargo::warning={:?} {}", std::env::var("SC_LATER").ok(), String::from_utf8(made).unwrap());\n'
        '    println!("cargo::rerun-if-changed=build.rs");\n}\n'
    ),
    'wonders/src/lib.rs': 'pub fn wonders() {}\n',
    # Says what it saw, and goes on without a file or a variable.
    'knows/src/lib.rs': (
        '#[proc_macro]\npub fn seen(_: proc_macro::TokenStream) -> proc_macro::TokenStream {\n'
        '    let flag = std::env::var("SC_FLAG").unwrap_or("unset".into());\n'
        '    let token = std::env::var("SC_TOKEN").map_or(0, |t| t.len());\n'
        '    let file = std::fs::read_to_string("settings.txt").unwrap_or("no file".into());\n'
        '    format!("{:?}", format!("{flag} {token} {file}")).parse().unwrap()\n}\n'
    ),
    'settings.txt': 'from disk',
    'flagged/build.rs': (
        'fn main() {\n    println!("cargo::rerun-if-env-changed=SC_FLAG");\n'
        '    println!("cargo::rerun-if-env-changed=SC_TOKEN");\n'
        '    println!("cargo::rerun-if-changed=../settings.txt");\n}\n'
    ),
    'flagged/src/lib.rs': 'pub const SEEN: &str = knows::seen!();\n',
    'starts/build.rs': (
        'fn main() {\n    let say = "echo \\"$(id -u) $(id -g) $SC_FLAG $(read x <~/.toolrc; echo $x)\\"";\n'
        '    let said = std::process::Command::new("sh").args(["-c", say]).output().unwrap().stdout;\n'
        '    println!("cargo::warning=tool {}", String::from_utf8(said).unwrap());\n'
        '    println!("cargo::rerun-if-changed=build.rs");\n}\n'
    ),
    'starts/src/lib.rs': 'pub fn starts() {}\n',
    'becomes/build.rs': (
        'use std::os::unix::process::CommandExt;\n'
        'fn main() {\n    println!("cargo::rerun-if-changed=build.rs");\n'
        '    let say = "echo cargo::warning=became $SC_FLAG";\n'
        '    panic!("{}", std::process::Command::new("sh").args(["-c", say]).exec());\n}\n'
    ),
    'becomes/src/lib.rs': 'pub fn becomes() {}\n',
    'runs/src/lib.rs': (
        '#[proc_macro]\npub fn said(_: proc_macro::TokenStream) -> proc_macro::TokenStream {\n'
        '    let said = std::process::Command::new("sh").args(["-c", "echo $SC_FLAG"]).output();\n'
        '    format!("{:?}", String::from_utf8(said.unwrap().stdout).unwrap()).parse().unwrap()\n}\n'
    ),
    'hears/src/lib.rs': 'pub const SAID: &str = runs::said!();\n',
    'machine/build.rs': (
        'fn main() {\n    let host = std::fs::read_to_string("/proc/version").is_ok();\n'
        '    println!("cargo::warning=host {host}");\n    println!("cargo::rerun-if-changed=build.rs");\n}\n'
    ),
    'machine/src/lib.rs': 'pub fn machine() {}\n',
    'sleeps/build.rs': (
        'fn main() {\n    std::thread::sleep(std::time::Duration::from_secs(15));\n'
        '    println!("cargo::rerun-if-changed=build.rs");\n}\n'
    ),
    'sleeps/src/lib.rs': 'pub fn sleeps() {}\n',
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
    'native': [], 'after': ['native'], 'tokened': [], 'asks': [], 'writes': [], 'wonders': [], 'knows': [],
    'flagged': ['knows'], 'starts': [], 'machine': [], 'becomes': [], 'runs': [], 'hears': ['runs'], 'sleeps': ['relays'],
    'app': ['plain', 'expands', 'generated', 'placed', 'outside', 'derives', 'assembled',
            'native', 'after', 'tokened', 'asks', 'writes', 'wonders', 'traces', '../away', 'relays',
            'flagged', 'starts', 'machine', 'becomes', 'hears'],
    'traces': [], '../away': [], 'relays': ['traces', '../away'],
}

# What a program can ask a machine in other ways than by the path of a file. Each is a build
# script of its own that says what it saw, and some are macros too. Those in HERE ask what a
# worker cannot answer.
ASKS = {
    'all_vars': 'std::env::vars().filter(|v| v.0.starts_with("APP_")).map(|v| v.0).collect::<Vec<_>>()',
    'connects': 'std::os::unix::net::UnixStream::connect(std::env::var("HOME").unwrap() + "/socket").is_ok()',
    'enters': '(std::env::set_current_dir("../odd/empty").is_ok(), std::env::set_current_dir("../odd").is_ok())',
    'lists': 'list("../odd")',
    'broken': '(list("."), std::fs::read_link("gone").ok())',
    'unflagged': 'raw(unsafe { open(c"../odd".as_ptr(), 0) })',
    'newer': 'raw(unsafe { syscall(437, -100, c"../odd".as_ptr(), [0u64; 3].as_ptr(), 24i64) } as i32)',
    'ring': 'unsafe { syscall(425, 4, [0u64; 15].as_mut_ptr()) } >= 0',
    'memory': 'std::path::Path::new("/dev/shm/NAME").exists()',
    'groups': 'unsafe { getgroups(0, 0) }',
    'foreign': 'std::process::Command::new("../odd/small").status().map(|s| s.code()).ok()',
    'around': 'around()',
    'whole': 'std::fs::read("/proc/self/environ").unwrap().windows(4).any(|w| w == b"APP_")',
}
HERE = {'connects', 'newer', 'ring', 'memory', 'groups', 'foreign', 'whole'}
ASKED = (
    '#![allow(dead_code)]\nextern "C" {\n    fn open(p: *const std::ffi::c_char, flags: i32, ...) -> i32;\n'
    '    fn syscall(n: i64, ...) -> i64;\n    fn getgroups(n: i32, to: usize) -> i32;\n}\n'
    'fn list(d: &str) -> Vec<String> {\n    let mut all: Vec<_> = std::fs::read_dir(d).into_iter().flatten().flatten()\n'
    '        .map(|e| format!("{:?} {:?} {:?}", e.file_name(), e.file_type().unwrap(), std::fs::read_link(e.path()).ok())).collect();\n'
    '    all.sort();\n    all\n}\n'
    # getdents64, without saying before that it wants to list.
    'fn raw(fd: i32) -> Vec<String> {\n    let mut b = vec![0u8; 9999];\n'
    '    let n = unsafe { syscall(if cfg!(target_arch = "x86_64") { 217 } else { 61 }, fd, b.as_mut_ptr(), b.len()) };\n'
    '    let (mut at, mut all) = (0, vec![]);\n    while (at as i64) < n {\n'
    '        let name = b[at + 19..].split(|c| *c == 0).next().unwrap();\n'
    '        all.push(String::from_utf8_lossy(name).into_owned());\n'
    '        at += u16::from_ne_bytes([b[at + 16], b[at + 17]]) as usize;\n    }\n    all.sort();\n    all\n}\n'
    # Through a link of its own.
    'fn around() -> Option<String> {\n    let to = std::env::var("OUT_DIR").unwrap() + "/link";\n'
    '    std::os::unix::fs::symlink(std::env::current_dir().unwrap().join("../odd"), &to).unwrap();\n'
    '    std::fs::read_to_string(to + "/file").ok()\n}\n'
)
for name, what in ASKS.items():
    FILES[f'{name}/build.rs'] = (
        ASKED + f'fn main() {{\n    let seen = {what};\n    println!("cargo::warning={name} {{seen:?}}");\n'
        '    println!("cargo::rerun-if-changed=build.rs");\n}\n')
    FILES[f'{name}/src/lib.rs'] = f'pub fn {name}() {{}}\n'
    DEPENDS[name] = []
MACROS = ('all_vars', 'connects')
FILES['sees/src/lib.rs'] = '#![allow(unused_must_use)]\n' + ASKED.replace('#![allow(dead_code)]\n', '#[allow(dead_code)]\n') + ''.join(
    f'#[proc_macro]\npub fn {n}(_: proc_macro::TokenStream) -> proc_macro::TokenStream {{\n    let seen = {ASKS[n]};\n'
    '    format!("{:?}", format!("{seen:?}")).parse().unwrap()\n}\n' for n in MACROS)
DEPENDS['sees'] = []
for n in MACROS:
    FILES[f'm_{n}/src/lib.rs'] = f'pub const SEEN: &str = sees::{n}!();\n'
    DEPENDS[f'm_{n}'] = ['sees']
# It declares a file that only the user can read, and nobody opens it.
FILES['declares/build.rs'] = 'fn main() {\n    println!("cargo::rerun-if-changed={}/.mytoken", std::env::var("HOME").unwrap());\n}\n'
FILES['declares/src/lib.rs'] = 'pub const FIVE: i32 = derives::five!();\n'
DEPENDS['declares'] = ['derives']


class Workspace:
    def __init__(self, top):
        self.top, self.root = top, top / 'ws'
        self.renew()
        for name, deps in DEPENDS.items():
            deps = ''.join(f'{Path(d).name} = {{ path = "../{d}" }}\n' for d in deps)
            self.write(f'{name}/Cargo.toml', f'[package]\nname = "{Path(name).name}"\nversion = "0.1.0"\n'
                       f'edition = "2021"\n'
                       + ('links = "sc_n"\n' if name == 'native' else '') + f'[dependencies]\n{deps}'
                       + ('[lib]\nproc-macro = true\n' if name in ('derives', 'knows', 'runs', 'sees') else ''))
        (self.root / 'linked').symlink_to('data/a')
        (top / '.toolrc').write_text('mine')
        (top / '.mytoken').write_text(TOKEN)
        (top / '.mytoken').chmod(0o600)
        odd = self.root / 'odd'
        (odd / 'empty').mkdir(parents=True)
        (odd / 'file').write_text('text')
        (odd / 'link').symlink_to('file')
        (odd / 'gone').symlink_to('nowhere')
        (self.root / 'broken/gone').symlink_to('nowhere')
        # For a processor with 32 bits: exit(42).
        code = bytes.fromhex('b801000000bb2a000000cd80')
        start = 0x8048000
        (odd / 'small').write_bytes(
            b'\x7fELF\x01\x01\x01' + bytes(9)
            + struct.pack('<HHIIIIIHHHHHH', 2, 3, 1, start + 84, 52, 0, 0, 52, 32, 1, 0, 0, 0)
            + struct.pack('<IIIIIIII', 1, 0, start, start, 96, 96, 5, 4096) + code)
        (odd / 'small').chmod(0o755)
        self.tool('one')

    def renew(self):
        """New contents, so that nothing of an earlier build is in the store."""
        new = uuid.uuid4()
        for name, text in FILES.items():
            if name.endswith('build.rs'):  # A comment would not change the program.
                text += f'#[used]\nstatic NEW: [u8; 36] = *b"{new}";\n'
            elif name.endswith('.rs'):
                text += f'// {new}\n'
            self.write(name, text)
        time.sleep(2.1)

    def write(self, name, text):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def tool(self, says):
        tool = self.top / 'tools/make'
        tool.parent.mkdir(exist_ok=True)
        # A shell that nothing else starts, so that only this script can ask for it.
        reader = tool.with_name('reader')
        shutil.copy('/bin/sh', reader)
        tool.write_text(f'#!{reader}\necho {says}\n')
        tool.chmod(0o755)

    def meddle(self, built):
        """Older Cargo has all crates in one directory, where others are still being written."""
        other = self.root / 'target/debug/deps/libother-0000000000000000.rlib'
        while not built.wait(0.001):
            if other.parent.is_dir():
                other.write_bytes(os.urandom(100_000))
        other.unlink(missing_ok=True)

    def build(self, remote=None, only=(), incremental=False, split='off', what=('build',), **more):
        """Build from an empty target: exit status, messages, library digests, events."""
        at = more.pop('url', url)
        subprocess.run(['rm', '-rf', self.root / 'target'], check=True)
        (self.root / 'writes/made.txt').unlink(missing_ok=True)
        events = self.top / 'events'
        events.unlink(missing_ok=True)
        env = {'PATH': f'{sdk}:{self.top}/tools:/usr/bin:/bin', 'HOME': str(self.top), 'LC_ALL': 'C',
               'CARGO_HOME': str(self.top / 'cargo'), 'TMPDIR': str(self.top),
               'RUSTC': str(sdk / 'rustc'), 'CARGO_INCREMENTAL': str(int(incremental)),
               'CARGO_PROFILE_DEV_SPLIT_DEBUGINFO': split, **more}
        if remote is not None:
            env |= {'RUSTC_WRAPPER': str(worker), 'KIRI_STORE_URL': at, 'KIRI_STORE_INSTANCE': instance,
                    'KIRI_NATIVE_METRICS': str(events), 'KIRI_REMOTE': 'on' if remote else 'off'}
        built = threading.Event()
        writer = threading.Thread(target=self.meddle, args=(built,))
        writer.start()
        # `sleeps` is only built by name.
        what = (*what, '-p', 'app', '--offline') if not only or only[0] == '--' else (*what, '--offline')
        start = time.monotonic()
        done = subprocess.run([sdk / 'cargo', *what, *only], cwd=self.root, env=env, capture_output=True,
                              text=True, timeout=900)
        self.took = time.monotonic() - start
        built.set()
        writer.join()
        # Results are stored after Cargo has ended, and then the session says so.
        until = time.monotonic() + 120
        while remote is not None and not (events.exists() and '"phase":"session"' in events.read_text()):
            assert time.monotonic() < until, 'the session does not end'
            time.sleep(0.1)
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
        told = events.read_text() if events.exists() else ''
        assert TOKEN not in told
        rows = [json.loads(l) for l in told.splitlines()]
        return done.returncode, sorted(messages), digests, rows


class Relay(socketserver.ThreadingTCPServer):
    """Stands in front of a service and stops passing anything on while an action runs."""
    daemon_threads = allow_reuse_address = True

    def __init__(self, behind):
        super().__init__(('127.0.0.1', 0), None)
        self.behind, self.url = behind, f'grpc://127.0.0.1:{self.server_address[1]}'
        self.silent, self.last, self.passed = False, time.monotonic(), 0
        threading.Thread(target=self.serve_forever, daemon=True).start()
        threading.Thread(target=self.watch, daemon=True).start()

    def watch(self):
        # Only a long action, or the end of the build, leaves the line quiet.
        while not self.silent:
            time.sleep(0.1)
            self.silent = self.passed > 100_000 and time.monotonic() - self.last > 4

    def finish_request(self, client, _):
        kind, _, at = self.behind.partition('://')
        if kind == 'reapi+unix':
            server = socket.socket(socket.AF_UNIX)
            server.connect(at)
        else:
            host, port = at.rsplit(':', 1)
            server = socket.create_connection((host, int(port)))
        back = threading.Thread(target=self.copy, args=(server, client), daemon=True)
        back.start()
        self.copy(client, server)
        back.join()

    def copy(self, source, to):
        try:
            while data := source.recv(1 << 16):
                while self.silent:
                    time.sleep(1)
                self.last, self.passed = time.monotonic(), self.passed + len(data)
                to.sendall(data)
            to.shutdown(socket.SHUT_WR)
        except OSError:
            pass


def received(folder, words):
    """Which of the words are in what the service keeps."""
    found = set()
    for f in filter(Path.is_file, Path(folder).rglob('*')):
        data = f.read_bytes()
        if data.startswith(b'\x28\xb5\x2f\xfd'):
            data = subprocess.run(['zstd', '-dcq'], input=data, stdout=subprocess.PIPE, check=True).stdout
        found |= {w for w in words if w.encode() in data}
    return found


def crates(rows, phase):
    return {r['crate'] for r in rows if r.get('phase') == phase}


def scripts(rows, phase):
    return {r['package'] for r in rows if r.get('phase') == phase}


def reasons(rows):
    return [(r.get('crate') or r.get('package'), r['reason']) for r in rows if r.get('reason')]


def lacking(rows):
    """The scripts that ran here because two runs on a worker were not enough."""
    lacked = 'it lacked files in 2 runs'
    return {r['package'] for r in rows if 'package' in r and r.get('reason', '').startswith(lacked)}


def output(ws):
    app = ws.root / 'target/debug/app'
    return subprocess.run([app], capture_output=True, text=True, check=True).stdout


with tempfile.TemporaryDirectory(dir=os.environ.get('TMPDIR')) as top:
    ws = Workspace(Path(top).resolve())
    # A command gets two runs on a worker. What it lacked in the second one too, the next
    # build sends at once.
    code, messages, _, rows = ws.build(remote=True)
    assert code == 0, messages
    late = lacking(rows)
    assert scripts(rows, 'script_remote') | late == SCRIPTS, reasons(rows)
    assert crates(rows, 'library_remote') == LIBRARIES | LINKS, reasons(rows)
    ws.renew()

    code, messages, plain, _ = ws.build()
    assert code == 0, messages
    said = output(ws)
    assert said.count('panicked at') == 12 and str(ws.top / 'away/src/lib.rs') in said, said

    code, remote_messages, remote, rows = ws.build(remote=True)
    assert code == 0, remote_messages
    assert remote_messages == messages, remote_messages
    assert output(ws) == said
    expected = LIBRARIES | LINKS
    got = crates(rows, 'library_remote')
    assert got == expected, (got ^ expected, reasons(rows))
    assert scripts(rows, 'script_remote') == SCRIPTS, reasons(rows)
    assert scripts(rows, 'script_remote_declined') == LOCAL_SCRIPTS, reasons(rows)
    runs = {r['package']: r['rounds'] for r in rows if r.get('phase') == 'script_remote'}
    differ = sorted(n for n in plain | remote if plain.get(n) != remote.get(n))
    assert not differ, f'other bytes than plain Cargo: {differ}'

    code, local_messages, local, rows = ws.build(remote=False)
    assert code == 0 and crates(rows, 'library_hit') == LIBRARIES | LINKS, reasons(rows)
    assert scripts(rows, 'script_hit') >= SCRIPTS, reasons(rows)
    assert local == remote and local_messages == messages and output(ws) == said

    # What a script asked for on the worker is in its key, and so are the tools of this machine.
    for change, want in (({'SC_LATER': 'x'}, 'Some("x") one'), ({}, 'None two')):
        if not change:
            ws.tool('two')
            time.sleep(2.1)
        code, now, _, rows = ws.build(remote=True, **change)
        assert code == 0 and any(want in m for m in now), now
        # A variable of the user stays here, and whoever asks for it too.
        kind = 'script_remote_declined' if change else 'script_remote'
        assert 'wonders' in scripts(rows, kind), (want, reasons(rows))
        # Whoever built the rest, it is found under the same keys.
        assert crates(rows, 'library_hit') == LIBRARIES | LINKS, reasons(rows)

    # Variables of the user, one of them from Cargo's settings. Whatever may read one runs
    # here, declared or not, and nobody is told the value.
    only = [w for n in ('flagged', 'starts', 'tokened', 'asks', 'native', 'becomes', 'hears') for w in ('-p', n)]
    only += ['--config', f'env.SC_SET="{TOKEN}"']
    secret = {'SC_FLAG': 'on', 'SC_TOKEN': TOKEN, 'SSH_PRIVATE_KEY': TOKEN, 'CARGO_SC': TOKEN}
    marker = str(uuid.uuid4())
    for name in ('flagged/src/lib.rs', 'starts/build.rs', 'starts/src/lib.rs', 'tokened/build.rs', 'asks/build.rs',
                 'asks/src/lib.rs', 'native/build.rs', 'becomes/build.rs', 'hears/src/lib.rs'):
        ws.write(name, FILES[name] + f'// {marker}\n')
    time.sleep(2.1)
    code, messages, plain, _ = ws.build(only=only, **secret)
    assert code == 0 and any('on mine' in m for m in messages), messages
    code, remote_messages, remote, rows = ws.build(remote=True, only=only, **secret)
    assert code == 0 and remote_messages == messages, (remote_messages, messages, reasons(rows))
    assert remote == plain, reasons(rows)
    assert 'starts' in crates(rows, 'library_remote'), reasons(rows)
    here = {'starts', 'tokened', 'asks', 'native', 'becomes'}
    assert crates(rows, 'library_remote_declined') >= {'flagged', 'asks', 'hears'}, reasons(rows)
    assert scripts(rows, 'script_remote_declined') >= here, reasons(rows)
    code, local_messages, local, _ = ws.build(remote=False, only=only, **secret)
    assert code == 0 and local_messages == messages and local == plain, local_messages

    # Other ways to ask, without and with variables that stay here.
    listener = socket.socket(socket.AF_UNIX)
    os.chdir(ws.top)
    listener.bind('socket')
    listener.listen()
    os.chdir('/')
    shared = Path('/dev/shm', uuid.uuid4().hex)
    shared.write_text('')
    only = [w for n in (*ASKS, *(f'm_{n}' for n in MACROS), 'declares') for w in ('-p', n)]
    for turn, more in enumerate(({}, {}, {'APP_MODE': 'on', 'APP_TOKEN': TOKEN})):
        for name in only[1::2]:
            for file in (f'{name}/build.rs', f'{name}/src/lib.rs'):
                if file in FILES:
                    ws.write(file, FILES[file].replace('/dev/shm/NAME', str(shared)) + f'// {uuid.uuid4()}\n')
        time.sleep(2.1)
        code, messages, plain, _ = ws.build(only=only, **more)
        assert code == 0 and len(messages) >= len(ASKS), messages
        code, remote_messages, remote, rows = ws.build(remote=True, only=only, **more)
        other = set(messages) ^ set(remote_messages)
        differ = sorted(n for n in plain | remote if plain.get(n) != remote.get(n))
        assert code == 0 and not other and not differ, (other, differ, reasons(rows))
        # With such variables, nobody can tell which of them a program reads that is no compiler.
        here = HERE | ({'all_vars'} if more else set())
        if turn == 0:
            here |= lacking(rows)
        assert scripts(rows, 'script_remote_declined') == here, reasons(rows)
        here = {'m_connects'} | ({'m_all_vars'} if more else set())
        assert crates(rows, 'library_remote_declined') == here, reasons(rows)
        code, local_messages, local, rows = ws.build(remote=False, only=only, **more)
        assert code == 0 and local_messages == messages and local == plain, set(messages) ^ set(local_messages)
        assert scripts(rows, 'script_hit') >= set(ASKS), reasons(rows)
    shared.unlink()
    listener.close()
    for folder in kept_in:
        found = received(folder, {marker, TOKEN})
        assert found == {marker}, f'the service has the token: {TOKEN in found}'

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

    # A macro reads a file that nothing names.
    ws.write('expands/src/lib.rs', 'exports::make!(Made);\npub fn expanded() -> i32 { Made(4).get() }\n')
    ws.write('hidden.txt', '6')
    ws.write('derives/src/lib.rs', (
        '#[proc_macro]\npub fn five(_: proc_macro::TokenStream) -> proc_macro::TokenStream {\n'
        '    std::fs::read_to_string("hidden.txt").expect("prepare first").parse().unwrap()\n}\n'))
    time.sleep(2.1)
    code, remote_messages, _, rows = ws.build(remote=True)
    assert code == 0 and ' 6 ' in output(ws), (remote_messages, reasons(rows))
    assert 'app' in crates(rows, 'library_remote'), reasons(rows)

    # Debug information in files of its own.
    for split, suffix in (('unpacked', '.dwo'), ('packed', '.dwp')):
        code, messages, plain, _ = ws.build(split=split)
        assert code == 0 and any(n.endswith(suffix) for n in plain), (messages, sorted(plain))
        code, messages, split_remote, rows = ws.build(remote=True, split=split)
        assert code == 0 and crates(rows, 'library_remote') == expected, (messages, reasons(rows))
        other = sorted(n for n in plain | split_remote if plain.get(n) != split_remote.get(n))
        assert not other, (split, other, reasons(rows))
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

    # With state from a store a compile is quicker here than on a worker without.
    # The state of a compile that takes only a moment may not be stored, or not loaded.
    code, messages, _, rows = ws.build(remote=False, incremental=True)
    kept = crates(rows, 'state_stored')
    assert code == 0 and kept, (messages, reasons(rows))
    ws.write('plain/src/part.rs', f'pub const X: i32 = 7; // {uuid.uuid4()}\n')
    time.sleep(2.1)
    code, messages, _, rows = ws.build(remote=True, incremental=True)
    assert code == 0 and output(ws).startswith('7 '), messages
    loaded = crates(rows, 'state_loaded')
    assert loaded and loaded <= crates(rows, 'library_remote_declined'), reasons(rows)
    asked = loaded | crates(rows, 'state_not_loaded')
    assert kept & crates(rows, 'library_miss') <= asked, (kept, asked, reasons(rows))

    # Nobody waits twice for a service without workers, or for one that goes silent.
    def alone(what, at, **more):
        for name in ('traces/src/lib.rs', 'relays/src/lib.rs', 'sleeps/src/lib.rs', 'sleeps/build.rs'):
            ws.write(name, FILES[name] + f'// {uuid.uuid4()}\n')
        time.sleep(2.1)
        code, messages, _, rows = ws.build(remote=True, only=('-p', 'sleeps'), url=at, **more)
        assert code == 0, messages
        said = [r for r in reasons(rows) if 'no answer' in r[1]]
        waits.append(f'{what} {ws.took:.0f} s')
        return ws.took, said

    waits = []
    for at in idle:
        took, said = alone('no workers', at)
        assert 60 < took < 100 and said, (took, said)
    with Relay(url) as relay:
        took, said = alone('silence', relay.url, KIRI_REMOTE_TIMEOUT='20')
        assert relay.silent and took < 140 and said, (relay.silent, took, said)

print(f'remote runs: {len(expected)} compiles and {len(SCRIPTS)} build scripts ({runs}, late at first: '
      f'{sorted(late)}) run remotely and restored',
      f'locally, bytes equal plain Cargo; {waits}')
