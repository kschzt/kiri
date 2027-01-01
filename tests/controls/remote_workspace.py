"""A small workspace that is built with remote workers and compared with plain Cargo."""
import hashlib
import json
import os
import re
import struct
import subprocess
import threading
import time
import uuid
from pathlib import Path

LIBRARIES = {'plain', 'exports', 'expands', 'generated', 'placed', 'outside', 'assembled', 'native',
             'asks', 'traces', 'away', 'relays', 'flagged'}
TOKEN = uuid.uuid4().hex
LINKS = {'derives', 'knows', 'app', 'build_script_build'}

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
    'Cargo.toml': '[workspace]\nresolver = "2"\nmembers = ["*"]\nexclude = ["target", "odd", ".cargo"]\n',
    'plain/src/lib.rs': 'mod part;\npub fn plain() -> i32 { part::X }\nfn unused() {}\npub struct Held(pub i32);\n',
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
    'native/build.rs': (
        'use std::{env, path::Path, process::Command};\n'
        'fn main() {\n    let out = env::var("OUT_DIR").unwrap();\n    let out = Path::new(&out);\n'
        '    let run = |c: &mut Command| assert!(c.status().unwrap().success());\n'
        '    run(Command::new("cc").args(["-O1", "-c", "n.c", "-o"]).arg(out.join("sc_n.o")));\n'
        '    run(Command::new("ar").arg("crs").arg(out.join("libsc_n.a")).arg(out.join("sc_n.o")));\n'
        '    println!("cargo::rustc-link-search=native={}", out.display());\n'
        '    println!("cargo::rustc-link-lib=static=sc_n");\n    println!("cargo::rerun-if-changed=build.rs");\n}\n'
    ),
    'native/n.c': 'int sc_n(void) { return 48; }\n',
    'native/src/lib.rs': 'extern "C" {\n    fn sc_n() -> i32;\n}\npub fn n() -> i32 { unsafe { sc_n() } }\n',
    'asks/src/lib.rs': 'pub const FLAG: Option<&str> = option_env!("SC_FLAG");\n',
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
    # The warning quotes `Held` in the other crate.
    'quotes/src/lib.rs': 'pub fn same(x: plain::Held) { (&x).clone(); placed::place(); }\n',
    # The program includes a file that its library includes too, by the same path.
    'shares/src/lib.rs': 'pub const NOTE: &str = include_str!("../../shared.txt");\n',
    'shares/src/main.rs': 'fn main() {\n    println!("{} {}", shares::NOTE, include_str!("../../shared.txt"));\n}\n',
    'shared.txt': 'shared',
    # A macro that loads a library, which loads another, and so on.
    'loads/src/lib.rs': (
        'extern "C" {\n    fn dlopen(p: *const std::ffi::c_char, how: i32) -> *mut u8;\n'
        '    fn dlsym(l: *mut u8, n: *const std::ffi::c_char) -> *mut u8;\n}\n'
        '#[proc_macro]\npub fn loaded(_: proc_macro::TokenStream) -> proc_macro::TokenStream {\n'
        '    let first = std::ffi::CString::new(env!("CARGO_MANIFEST_DIR").to_owned() + "/../odd/chain/lib1.so").unwrap();\n'
        '    let f = unsafe { dlsym(dlopen(first.as_ptr(), 2), c"n1".as_ptr()) };\n'
        '    assert!(!f.is_null(), "it does not load");\n'
        '    let f: extern "C" fn() -> i32 = unsafe { std::mem::transmute(f) };\n    f().to_string().parse().unwrap()\n}\n'
    ),
    # Declares only the last one, so that a worker has to look for the others.
    'chained/build.rs': 'fn main() {\n    println!("cargo::rerun-if-changed=../odd/chain/lib4.so");\n}\n',
    'chained/src/main.rs': 'fn main() {\n    println!("{}", loads::loaded!());\n}\n',
    # rustc itself asks for this one too, for another reason.
    'jobs/src/lib.rs': 'pub const JOBS: Option<&str> = option_env!("MAKEFLAGS");\n',
    'sleeps/src/lib.rs': (
        '#[allow(long_running_const_eval)]\npub const SLOW: u64 = { let (mut x, mut i) = (1, 0); '
        'while i < 9_000_000 { x = x ^ (x << 1) ^ i; i += 1; } x };\n'
    ),
    'derives/src/lib.rs': (
        '#[proc_macro]\npub fn five(_: proc_macro::TokenStream) -> proc_macro::TokenStream {\n'
        '    "5".parse().unwrap()\n}\n'
    ),
    # libm is no part of what rustc links by itself on every target.
    'app/src/main.rs': (
        # A large program, so that it comes in pieces.
        '#[used]\nstatic ROOM: [u8; 9 << 20] = [7; 9 << 20];\n'
        '#[link(name = "m")]\nextern "C" {\n    fn cbrt(x: f64) -> f64;\n}\n'
        'fn main() {\n    println!("{} {} {} {} {} {} {} {} {}", plain::plain(), expands::expanded(),\n'
        '        generated::G, placed::place(), outside::NOTE, derives::five!(),\n'
        '        unsafe { cbrt(27.0) }, assembled::first(), native::n());\n'
        '    std::panic::set_hook(Box::new(|i| println!("{i}")));\n    relays::relay();\n' + USES + '}\n'
    ),
}
DEPENDS = {
    'plain': [], 'exports': [], 'expands': ['exports'], 'generated': [], 'placed': [],
    'outside': [], 'derives': [], 'assembled': [], 'native': [], 'asks': [], 'knows': [],
    'flagged': ['knows'], 'quotes': ['plain', 'placed'], 'shares': [], 'loads': [], 'chained': ['loads'],
    'jobs': [], 'sleeps': ['relays'],
    'app': ['plain', 'expands', 'generated', 'placed', 'outside', 'derives', 'assembled',
            'native', 'asks', 'traces', '../away', 'relays', 'flagged'],
    'traces': [], '../away': [], 'relays': ['traces', '../away'],
}

# What a program can ask a machine in other ways than by a file that is named. Each is a macro that
# says what it saw. Those in HERE ask what a worker cannot answer.
ASKS = {
    'all_vars': 'std::env::vars().filter(|v| v.0.starts_with("APP_")).map(|v| v.0).collect::<Vec<_>>()',
    'connects': 'std::os::unix::net::UnixStream::connect(home() + "/socket").is_ok()',
    'enters': 'enter()',
    'lists': 'list("odd")',
    'broken': '(list(&(package() + "/..")), std::fs::read_link(package() + "/gone").ok())',
    'unflagged': 'raw(unsafe { open(c"odd".as_ptr(), 0) })',
    'newer': 'raw(unsafe { syscall(437, -100, c"odd".as_ptr(), [0u64; 3].as_ptr(), 24i64) } as i32)',
    'ring': 'unsafe { syscall(425, 4, [0u64; 15].as_mut_ptr()) } >= 0',
    'memory': 'std::path::Path::new("/dev/shm/NAME").exists()',
    'groups': 'unsafe { getgroups(0, 0) }',
    'foreign': 'std::process::Command::new("odd/small").status().map(|s| s.code()).ok()',
    'starts': 'std::process::Command::new("sh").args(["-c", "echo $APP_MODE"]).output().map(|o| o.stdout).ok()',
    # As `proc-macro-crate` finds the names of a package's dependencies. Cargo reads all variables.
    'located': '''std::process::Command::new(std::env::var("CARGO").unwrap()).args(["locate-project", "--workspace",
        "--message-format=plain", &format!("--manifest-path={}/Cargo.toml", package())]).output().map(|o| o.stdout).ok()''',
    'asks_around': 'shell("uname -a; id; ls -U ../odd; cat ../note.txt")',
    'limited': 'shell("cat /proc/self/cgroup")',
    'touches': 'shell("echo x > $HOME/touched")',
    'tuned': 'shell("cc -march=native -E -x c /dev/null || cc -mcpu=native -E -x c /dev/null")',
    # Its variables are given, so nothing reads all of them.
    'cleared': 'std::process::Command::new("/bin/sh").env_clear().args(["-c", "echo x"]).output().map(|o| o.stdout).ok()',
    'around': 'go_around()',
    'whole': 'std::fs::read("/proc/self/environ").unwrap().windows(4).any(|w| w == b"APP_")',
    'below': 'go_below()',
    'through': 'std::fs::read_to_string("odd/empty/../file").ok()',
    # What it leads to is there from the start.
    'linked': 'std::path::Path::new("odd/linked").exists()',
    'temporary': '(std::env::temp_dir(), std::env::temp_dir().join("cached.bin").exists())',
    'leaves': 'std::fs::write(std::env::temp_dir().join("left"), "x").is_ok()',
    'jobserver': 'std::env::var("MAKEFLAGS").ok()',
    'preload': 'std::env::var("LD_PRELOAD").ok()',
    'secret': 'std::fs::read("/etc/shadow").is_ok()',
    'closed': 'std::fs::read_to_string(home() + "/closed/token").map(|t| t.len()).ok()',
    # A program of many files, which it opens one after the other.
    'python': 'shell("python3 -c \'import json, decimal; print(json.dumps([1]))\'")',
    # The control puts a folder here. The build script names it, so its files are sent from the start.
    'unsorted': 'std::fs::read_dir("ASSETS").into_iter().flatten().flatten().map(|e| e.file_name()).collect::<Vec<_>>()',
    'settings': 'std::fs::read_to_string(home() + "/app.conf").map(|t| t.len()).ok()',
}
HERE = {'connects', 'ring', 'memory', 'foreign', 'whole', 'below', 'leaves', 'secret', 'closed', 'limited',
        'touches', 'tuned'}
# These can have read a variable of the user's, if one is set that stays here.
READ = {'python', 'all_vars', 'starts', 'cleared', 'located', 'asks_around', 'jobserver', 'preload'}
FILES['sees/src/lib.rs'] = (
    '#![allow(unused_must_use)]\nextern "C" {\n    fn open(p: *const std::ffi::c_char, flags: i32, ...) -> i32;\n'
    '    fn syscall(n: i64, ...) -> i64;\n    fn getgroups(n: i32, to: usize) -> i32;\n}\n'
    'fn home() -> String { std::env::var("HOME").unwrap() }\n'
    'fn package() -> String { std::env::var("CARGO_MANIFEST_DIR").unwrap() }\n'
    'fn shell(c: &str) -> Option<Vec<u8>> {\n'
    '    std::process::Command::new("sh").args(["-c", c]).current_dir(package()).output().map(|o| o.stdout).ok()\n}\n'
    'fn enter() -> (bool, bool) {\n    let (cwd, to) = (std::env::current_dir().unwrap(), std::env::set_current_dir::<&str>);\n'
    '    let done = (to("odd/empty").is_ok(), to("../../odd").is_ok());\n    std::env::set_current_dir(cwd).unwrap();\n    done\n}\n'
    'fn list(d: &str) -> Vec<String> {\n    let mut all: Vec<_> = std::fs::read_dir(d).into_iter().flatten().flatten()\n'
    '        .map(|e| format!("{:?} {:?} {:?}", e.file_name(), e.file_type().unwrap(), std::fs::read_link(e.path()).ok()))\n'
    # Cargo and the control change these while others compile.
    '        .filter(|e| !e.starts_with("\\"target") && !e.starts_with("\\"Cargo.lock")).collect();\n'
    '    all.sort();\n    all\n}\n'
    # getdents64, without saying before that it wants to list.
    'fn raw(fd: i32) -> Vec<String> {\n    let mut b = vec![0u8; 9999];\n'
    '    let n = unsafe { syscall(if cfg!(target_arch = "x86_64") { 217 } else { 61 }, fd, b.as_mut_ptr(), b.len()) };\n'
    '    let (mut at, mut all) = (0, vec![]);\n    while (at as i64) < n {\n'
    '        let name = b[at + 19..].split(|c| *c == 0).next().unwrap();\n'
    '        all.push(String::from_utf8_lossy(name).into_owned());\n'
    '        at += u16::from_ne_bytes([b[at + 16], b[at + 17]]) as usize;\n    }\n    all.sort();\n    all\n}\n'
    # Through a link of its own.
    'fn go_around() -> Option<String> {\n    let to = std::env::temp_dir().join("link");\n'
    '    std::os::unix::fs::symlink(std::env::current_dir().unwrap().join("odd"), &to).unwrap();\n'
    '    let text = std::fs::read_to_string(to.join("file")).ok();\n    std::fs::remove_file(to).unwrap();\n    text\n}\n'
    'fn go_below() -> bool {\n    let dir = std::fs::File::open("odd").unwrap();\n'
    '    let fd = std::os::fd::AsRawFd::as_raw_fd(&dir);\n'
    '    std::path::Path::new(&format!("/proc/self/fd/{fd}/1")).exists()\n}\n'
) + ''.join(
    f'#[proc_macro]\npub fn {n}(_: proc_macro::TokenStream) -> proc_macro::TokenStream {{\n    let seen = {what};\n'
    '    format!("{:?}", format!("{seen:?}")).parse().unwrap()\n}\n' for n, what in ASKS.items())
DEPENDS['sees'] = []
for n in ASKS:
    FILES[f'm_{n}/src/lib.rs'] = f'pub const SEEN: &str = sees::{n}!();\n'
    DEPENDS[f'm_{n}'] = ['sees']
FILES['m_unsorted/build.rs'] = 'fn main() {\n    println!("cargo::rerun-if-changed=ASSETS");\n}\n'
# It declares a file that only the user can read, and nobody opens it.
FILES['declares/build.rs'] = 'fn main() {\n    println!("cargo::rerun-if-changed={}/.mytoken", std::env::var("HOME").unwrap());\n}\n'
FILES['declares/src/lib.rs'] = 'pub const FIVE: i32 = derives::five!();\n'
DEPENDS['declares'] = ['derives']
# One compile keeps the only worker busy, longer than the many beside it may wait.
MANY = [f'many{i}' for i in range(8)]
FILES['long/src/lib.rs'] = FILES['sleeps/src/lib.rs'].replace('9_000_000', '30_000_000')
DEPENDS['long'] = []
for n, deps in (('before', []), *((n, ['before']) for n in MANY), ('after', ['long']), ('later', ['after'])):
    FILES[f'{n}/src/lib.rs'] = f'pub const NAME: &str = "{n}";\n'
    DEPENDS[n] = deps


class Workspace:
    def __init__(self, top, worker, sdk, url, instance):
        self.top, self.root = top, top / 'ws'
        self.worker, self.sdk, self.url, self.instance = worker, sdk, url, instance
        self.renew()
        for name, deps in DEPENDS.items():
            deps = ''.join(f'{Path(d).name} = {{ path = "../{d}" }}\n' for d in deps)
            self.write(f'{name}/Cargo.toml', f'[package]\nname = "{Path(name).name}"\nversion = "0.1.0"\n'
                       f'edition = "2021"\n'
                       + f'[dependencies]\n{deps}'
                       + ('[lib]\nproc-macro = true\n' if name in ('derives', 'knows', 'sees', 'loads') else ''))
        # What Python makes is closed to others, and so is all that is in it.
        top.chmod(0o755)
        (top / 'cached.bin').write_text('here')
        (top / 'app.conf').write_text('settings')
        (top / 'closed').mkdir(mode=0o700)
        (top / 'closed/token').write_text(TOKEN)
        (top / '.mytoken').write_text(TOKEN)
        (top / '.mytoken').chmod(0o600)
        odd = self.root / 'odd'
        (odd / 'empty').mkdir(parents=True)
        (odd / 'file').write_text('text')
        (odd / '1').write_text('')
        (odd / 'link').symlink_to('file')
        (odd / 'gone').symlink_to('nowhere')
        (odd / 'linked').symlink_to('../m_linked/src/lib.rs')
        (self.root / 'm_broken/gone').symlink_to('nowhere')
        # For a processor with 32 bits: exit(42).
        code = bytes.fromhex('b801000000bb2a000000cd80')
        start = 0x8048000
        (odd / 'small').write_bytes(
            b'\x7fELF\x01\x01\x01' + bytes(9)
            + struct.pack('<HHIIIIIHHHHHH', 2, 3, 1, start + 84, 52, 0, 0, 52, 32, 1, 0, 0, 0)
            + struct.pack('<IIIIIIII', 1, 0, start, start, 96, 96, 5, 4096) + code)
        (odd / 'small').chmod(0o755)

    def chain(self, number):
        """Libraries of which each needs the next, and the last one gives the number."""
        (self.root / 'odd/chain').mkdir(exist_ok=True)
        for n in (4, 3, 2, 1):
            text = f'int n{n + 1}(void); int n{n}(void) {{ return n{n + 1}(); }}' if n < 4 else (
                f'int n4(void) {{ return {number}; }}')
            needs = ['-L.', f'-l{n + 1}'] if n < 4 else []
            subprocess.run(['cc', '-shared', '-fPIC', '-xc', '-', '-o', f'lib{n}.so', '-Wl,-rpath,$ORIGIN', *needs],
                           cwd=self.root / 'odd/chain', input=text, text=True, check=True)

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

    def meddle(self, built):
        """Older Cargo has all crates in one directory, where others are still being written."""
        other = self.root / 'target/debug/deps/libother-0000000000000000.rlib'
        while not built.wait(0.001):
            if other.parent.is_dir():
                other.write_bytes(os.urandom(100_000))
        other.unlink(missing_ok=True)

    def build(self, remote=None, only=(), incremental=False, split='off', what=('build',), **more):
        """Build from an empty target, unless it is to be kept: exit status, messages, library digests, events."""
        at, kiri = more.pop('url', self.url), more.pop('kiri', None)
        if not more.pop('kept', False):
            subprocess.run(['rm', '-rf', self.root / 'target'], check=True)
        events = self.top / 'events'
        events.unlink(missing_ok=True)
        env = {'PATH': f'{self.sdk}:/usr/bin:/bin', 'HOME': str(self.top), 'LC_ALL': 'C',
               'CARGO_HOME': str(self.top / 'cargo'), 'TMPDIR': str(self.top),
               'RUSTC': str(self.sdk / 'rustc'), 'CARGO_INCREMENTAL': str(int(incremental)),
               'CARGO_PROFILE_DEV_SPLIT_DEBUGINFO': split, **more}
        if remote is not None:
            env |= {'RUSTC_WRAPPER': str(self.worker), 'KIRI_STORE_URL': at, 'KIRI_STORE_INSTANCE': self.instance,
                    'KIRI_NATIVE_METRICS': str(events), 'KIRI_REMOTE': 'on' if remote else 'off'}
        if kiri:
            del env['RUSTC_WRAPPER']
        env = {k: v for k, v in env.items() if v is not None}
        built = threading.Event()
        writer = threading.Thread(target=self.meddle, args=(built,))
        writer.start()
        # `sleeps` is only built by name.
        what = (*what, '-p', 'app', '--offline') if not only or only[0] == '--' else (*what, '--offline')
        start = time.monotonic()
        done = subprocess.run([kiri or self.sdk / 'cargo', *what, *only], cwd=self.root, env=env, capture_output=True,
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

    def compare(self, expected=frozenset(LIBRARIES | LINKS)):
        """Plain Cargo, workers and a later build without them make the same."""
        code, messages, _, rows = self.build(remote=True)
        assert code == 0, messages
        assert crates(rows, 'library_remote') == expected, reasons(rows)
        self.renew()

        code, messages, plain, _ = self.build()
        assert code == 0, messages
        said = output(self)
        assert said.count('panicked at') == 12 and str(self.top / 'away/src/lib.rs') in said, said

        code, remote_messages, remote, rows = self.build(remote=True)
        assert code == 0, remote_messages
        assert remote_messages == messages, remote_messages
        assert output(self) == said
        got = crates(rows, 'library_remote')
        assert got == expected, (got ^ expected, reasons(rows))
        differ = sorted(n for n in plain | remote if plain.get(n) != remote.get(n))
        assert not differ, f'other bytes than plain Cargo: {differ}'
        # Packed: the service takes one slow stream for each file.
        for r in rows:
            if r['phase'] == 'library_remote' and r['crate'] == 'app':
                assert r['output_bytes'] < 9 << 20, r['output_bytes']

        code, local_messages, local, rows = self.build(remote=False)
        assert code == 0 and crates(rows, 'library_hit') == expected, reasons(rows)
        assert local == remote and local_messages == messages and output(self) == said

    def renewed(self, names):
        """Arguments that build these, which have new contents."""
        for name in names:
            self.write(f'{name}/src/lib.rs', FILES[f'{name}/src/lib.rs'] + f'// {uuid.uuid4()}\n')
        time.sleep(2.1)
        return ('-j', '12', *(w for n in names for w in ('-p', n)))


def crates(rows, phase):
    return {r['crate'] for r in rows if r.get('phase') == phase}


def reasons(rows):
    return [(r.get('crate') or r.get('package'), r['reason']) for r in rows if r.get('reason')]


def output(ws, program='app'):
    app = ws.root / 'target/debug' / program
    return subprocess.run([app], capture_output=True, text=True, check=True).stdout


def told(messages):
    return [l for l in messages if 'not on remote workers' in l]
