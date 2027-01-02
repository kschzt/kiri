#!/usr/bin/env python3
"""Run build scripts on a REAPI service and compare them with plain Cargo. On Linux.

    remote_scripts.py WORKER SDK_BIN grpc://HOST:PORT INSTANCE [FOLDER]

Each script here says what it saw, and leaves files in OUT_DIR. On a worker it has to say the same and
leave the same files, or it has to run here. FOLDER is where the service keeps what it receives: no
value of a user's variable may be in it. SDK_BIN holds the real rustc and cargo of one toolchain.
"""
import hashlib
import os
import platform
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from remote_workspace import DEPENDS, FILES, TOKEN, Workspace, reasons

worker, sdk = (Path(p).resolve(strict=True) for p in sys.argv[1:3])
url, instance = sys.argv[3:5]
kept_in = sys.argv[5:6]
NATIVE = '-march=native' if platform.machine() == 'x86_64' else '-mcpu=native'
START = '''#![allow(unused)]
use std::{env, fs, io::{Read, Write}, os::unix::fs::PermissionsExt, path::{Path, PathBuf}, process::{Command, Stdio}};
fn out(name: &str) -> PathBuf { Path::new(&env::var("OUT_DIR").unwrap()).join(name) }
fn run(c: &mut Command) { assert!(c.status().unwrap().success()); }
fn said(c: &mut Command) -> String { String::from_utf8(c.output().unwrap().stdout).unwrap().trim().replace('\\n', "|") }
fn cc(from: &str, to: &str, more: &[&str]) { run(Command::new("cc").arg(from).arg("-o").arg(out(to)).args(more)) }
/// The way from OUT_DIR to the folder above the target directory, whose layout is Cargo's.
fn up() -> String { "../".repeat(out("").ancestors().take_while(|d| !d.ends_with("target")).count()) + "../" }
fn names(d: &str) -> Vec<String> {
    fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect()
}
'''
GETS = '#include <stdio.h>\n#include <stdlib.h>\nint main(void) {\n    char *v = getenv("SC_LATER");\n    puts(v ? v : "none");\n    return 0;\n}\n'
SCRIPTS = {
    # The usual work: C with headers of the system and its own, a program that runs, links and folders.
    'native': '''
        cc("n.c", "sc_n.o", &["-O1", "-c"]);
        run(Command::new("ar").arg("crs").arg(out("libsc_n.a")).arg(out("sc_n.o")));
        cc("main.c", "sc_tool", &[]);
        run(&mut Command::new(out("sc_tool")));
        std::os::unix::fs::symlink("sc_tool", out("sc_link")).unwrap();
        fs::create_dir(out("sc_dir")).unwrap();
        fs::write(out("sc_closed"), "x").unwrap();
        fs::set_permissions(out("sc_closed"), fs::Permissions::from_mode(0o600)).unwrap();
        println!("cargo::metadata=made={}", out("").display());
        println!("cargo::warning={:?}", (Path::new("/etc/os-release").exists(), Path::new("empty/x").is_dir()));''',
    # What another script made, and a program of it.
    'after': '''
        let made = env::var("DEP_SC_N_MADE").unwrap();
        run(&mut Command::new(Path::new(&made).join("sc_link")));
        fs::copy(Path::new(&made).join("sc_n.o"), out("sc_again")).unwrap();
        println!("cargo::warning={}", Path::new(&made).join("sc_dir").is_dir());''',
    # A folder of the user that is called like the one of a build script, with a private file beside it.
    'vendors': 'println!("cargo::metadata=include={}/out/vendor", env::var("HOME").unwrap());',
    'uses_vendor': 'println!("cargo::warning={}", Path::new(&env::var("DEP_SC_V_INCLUDE").unwrap()).join("v.h").exists());',
    # A copy has the mode of the original, and the next run writes over it.
    'copies': '''
        fs::copy("data.txt", out("sc_copy")).unwrap();
        let m = fs::metadata("data.txt").unwrap();
        println!("cargo::warning={:o} {:?}", m.permissions().mode(), m.modified().unwrap());''',
    # The system's files have another mode there.
    'copies_system': 'fs::copy("/etc/os-release", out("sc_system")).unwrap();',
    # Through what Cargo starts around rustc, if there is something.
    'probes': '''
        let rustc = env::var("RUSTC").unwrap();
        let probe = || match env::var("RUSTC_WRAPPER") {
            Ok(w) => { let mut c = Command::new(w); c.arg(&rustc); c }
            Err(_) => Command::new(&rustc),
        };
        fs::write(out("probe.rs"), "pub const V: Option<&str> = option_env!(\\"SC_FLAG\\");").unwrap();
        run(probe().args(["--crate-type=lib", "--emit=metadata", "-o"]).arg(out("sc_probe")).arg(out("probe.rs")));
        println!("cargo::warning={}", said(probe().arg("-vV")));''',
    # Files of another package, of which each names the next.
    'fetched': '''
        let (mut at, mut n) = ("0".to_owned(), 0);
        while at != "end" {
            let far = Path::new(&env::var("CARGO_HOME").unwrap()).join("registry/src/index/far-1.0.0/src");
            at = fs::read_to_string(far.join(at)).unwrap();
            n += 1;
        }
        println!("cargo::warning={n}");''',
    # A name that Cargo is told, and one that it is not.
    'declares_it': '''
        println!("cargo::rerun-if-env-changed=SC_TOKEN");
        println!("cargo::warning={}", env::var("SC_TOKEN").is_ok());''',
    'asks_it': 'println!("cargo::warning={}", env::var("SC_TOKEN").is_ok());',
    'takes_all': 'println!("cargo::warning={}", env::vars().filter(|v| v.0.starts_with("SC_")).count());',
    # A tool that only this machine has under this name.
    'finds': 'println!("cargo::warning={}", said(&mut Command::new("make")));',
    # Files of the user's, of which each names the next: more than there are attempts.
    'chain': '''
        let mut at = "0".to_owned();
        while at != "end" { at = fs::read_to_string(Path::new(&env::var("HOME").unwrap()).join("chain").join(at)).unwrap(); }''',
    'home': '''
        let home = PathBuf::from(env::var("CARGO_HOME").unwrap());
        let read = |n: &str| fs::read_to_string(home.join(n)).map_or(0, |t| t.len());
        println!("cargo::warning={} {}", read("note"), read("config.toml"));''',
    'pipes': 'println!("cargo::warning={}", said(Command::new("tac").arg("Cargo.toml")));',
    'shells': 'println!("cargo::warning={}", said(Command::new("sh").args(["-c", "echo $(id -u) $(id -g) $SC_FLAG"])));',
    # What `make install` does, and what asks about disks and attributes on the way.
    'installs': '''
        fs::write(out("sc_from"), "x").unwrap();
        let say = "cd $OUT_DIR && install -d sc_a/sc_b && install -m 755 sc_from sc_a/sc_b/sc_to && cp -p sc_from sc_kept && ls -l sc_a >&2 && rm -rf sc_from";
        run(Command::new("sh").args(["-c", say]));''',
    'becomes': '''
        println!("cargo::rerun-if-changed=build.rs");
        let e = std::os::unix::process::CommandExt::exec(Command::new("sh").args(["-c", "echo cargo::warning=became $SC_FLAG"]));
        panic!("{e}");''',
    # A tool that asks for a variable of its own, as an assembler does.
    'hears_tool': 'cc("gets.c", "sc_gets", &[]);\nprintln!("cargo::warning={}", said(&mut Command::new(out("sc_gets"))));',
    # One that loads no library.
    'silent': 'cc("gets.c", "sc_gets", &["-static"]);\nprintln!("cargo::warning={}", said(&mut Command::new(out("sc_gets"))));',
    # The job server: a place to work is taken, and given back.
    'jobs': '''
        let all = env::var("CARGO_MAKEFLAGS").unwrap();
        let fds = all.split("--jobserver-auth=").nth(1).unwrap().split(' ').next().unwrap();
        let (r, w) = fds.split_once(',').unwrap();
        let open = |n: &str| unsafe { <fs::File as std::os::fd::FromRawFd>::from_raw_fd(n.parse().unwrap()) };
        let mut token = [0];
        open(r).read_exact(&mut token).unwrap();
        open(w).write_all(&token).unwrap();
        println!("cargo::warning={} {fds}", env::var("NUM_JOBS").unwrap());''',
    # Cargo waits for whoever holds its output, and for no one else.
    'waits': 'Command::new("sh").arg("-c").arg("sleep 1; echo late > $OUT_DIR/sc_late").spawn().unwrap();',
    'leaves': '''
        Command::new("sleep").arg("2").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();''',
    # Places that are not this user's.
    'tries': '''
        println!("cargo::warning={:?}", (fs::write("/usr/sc_file", "x").is_ok(), fs::write("/etc/hostname", "x").is_ok(),
            fs::create_dir("/usr/lib/sc_dir").is_ok(), fs::write("/sc_file", "x").is_ok()));''',
    # It has what a link leads to, and asks for the link.
    'linked': 'println!("cargo::warning={}", Path::new("../odd/to_linked").exists());',
    # Paths that begin with OUT_DIR and lead elsewhere, to a file of this machine.
    'reads_above': '''
        let up = up() + "note.txt";
        let cat = said(Command::new("cat").arg(&up).current_dir(out("")));
        println!("cargo::warning={:?} {cat}", fs::read_to_string(out(&up)).unwrap());''',
    'writes_above': 'fs::write(out(&(up() + "target/debug/sc_above")), "x").unwrap();',
    'writes_by_link': '''
        let debug = out("").ancestors().find(|d| d.ends_with("debug")).unwrap().to_owned();
        std::os::unix::fs::symlink(debug, out("sc_up")).unwrap();
        fs::write(out("sc_up/sc_by_link"), "x").unwrap();''',
    # The modes and times of files, links and folders, of the package and beside it.
    'archives': '''
        let say = "cp -rP ../odd/kept own $OUT_DIR && tar -C .. -cf $OUT_DIR/sc_tar odd/kept archives/own && cd $OUT_DIR && stat -c '%n %a' kept kept/sub kept/sub/y own own/sub own/sub/x > sc_copy && cd - > /dev/null && stat -c '%n %a %y' ../odd/kept ../odd/kept/* ../odd/kept/sub/y own own/* own/sub/x > $OUT_DIR/sc_list";
        run(Command::new("sh").args(["-c", say]));''',
    # What it reads first says that it runs here. It must not work there until its end.
    'works': '''
        let any = fs::read_to_string("/proc/cpuinfo").is_ok();
        std::thread::sleep(std::time::Duration::from_secs(8));
        println!("cargo::warning={any}");''',
    'writes': 'fs::write("made.txt", "made").unwrap();',
    'closed': 'println!("cargo::warning={}", fs::read_dir("../../closed_to_all").is_ok());',
    'tuned': 'cc("n.c", "sc_n.o", &["-c", NATIVE]);',
    'tuned_by_file': 'fs::write(out("options"), NATIVE).unwrap();\ncc("n.c", "sc_n.o", &["-c", &format!("@{}", out("options").display())]);',
    'host': 'println!("cargo::warning={}", fs::read_to_string("/proc/cpuinfo").is_ok());',
    'first': '''
        println!("cargo::warning={}", fs::read_to_string("/proc/1/comm").unwrap().trim());''',
    'group': 'println!("cargo::warning={}", fs::read_to_string("/proc/self/cgroup").unwrap().trim().replace("\\n", "|"));',
    'names_it': 'println!("cargo::warning={}", said(Command::new("sh").args(["-c", "uname -a; id; cat /proc/version; grep MemTotal /proc/meminfo"])));',
    'lists': 'println!("cargo::warning={:?}", names("many"));\nprintln!("cargo::warning={}", said(Command::new("ls").args(["-U", "many"])));',
    # It takes another way once it finds the first of two files, and then the second is missing: that run
    # is ended, whatever it catches, writes and starts, and however it means to end.
    'ends': '''
        let _ = Command::new("sh").args(["-c", "true"]).status();
        let names = fs::read_to_string("names").unwrap();
        let mut names = names.lines();
        let mut there = || Path::new(names.next().unwrap()).exists();
        let first = there();
        let second = first && there();
        if first && !second {
            extern "C" fn goes_on(_: i32) {}
            extern "C" { fn signal(n: i32, f: extern "C" fn(i32)) -> usize; }
            for n in [1, 2, 15] { unsafe { signal(n, goes_on) }; }
            Command::new("sh").args(["-c", "while :; do [ -e /usr ]; echo x > $OUT_DIR/sc_child; done"]).spawn().unwrap();
            for _ in 0..80 {
                std::thread::sleep(std::time::Duration::from_millis(100));
                fs::write(out("sc_ends"), "wrong").unwrap();
            }
            std::process::exit(0);
        }
        fs::write(out("sc_ends"), "right").unwrap();
        println!("cargo::warning={first} {second} {}", Path::new("/etc/os-release").exists());
        println!("cargo::warning={}", Path::new(&env::var("HOME").unwrap()).join("nothing").exists());''',
    # Here this folder can be empty, and then a worker does not have it. Nothing is missing.
    'goes_on': '''
        let first = fs::read_to_string("names").unwrap().lines().next().unwrap().to_owned();
        let all = ["/usr/local", "/usr/local/sbin/sc_none", &first].map(|p| Path::new(p).exists());
        std::thread::sleep(std::time::Duration::from_millis(500));
        println!("cargo::warning={all:?} {}", Path::new("/usr/local/sbin/sc_other").exists());''',
    'lists_more': 'fs::write(out("sc_names"), names("many").join(" ")).unwrap();',
}
MORE = {
    'native/n.c': '#include <stdio.h>\n#include <math.h>\n#include "n.h"\nint sc_n(void) { return N + (int)sizeof(FILE *); }\n',
    'native/n.h': '#define N 40\n',
    'native/main.c': '#include <stdlib.h>\nint main(void) { return EXIT_SUCCESS; }\n',
    'native/empty/x/y': '',
    'copies/data.txt': 'data', 'note.txt': 'a note', 'archives/own/sub/x': 'x', 'odd/kept/sub/y': 'y', 'linked/data.txt': 'x',
    'hears_tool/gets.c': GETS, 'silent/gets.c': GETS,
    'tuned/n.c': 'int n(void) { return 1; }\n', 'tuned_by_file/n.c': 'int n(void) { return 1; }\n',
    **{f'lists/many/{uuid.uuid4().hex[:n % 9 + 3]}{n}': '' for n in range(60)},
    **{f'lists_more/many/a_long_name_of_a_file_{n}': '' for n in range(3000)},
}
# These ask what a worker cannot answer, or do there what it cannot bring here.
HERE = {'chain', 'writes_above', 'writes_by_link', 'works', 'copies_system', 'leaves', 'writes', 'closed', 'tuned', 'tuned_by_file', 'host', 'first', 'group', 'lists_more'}
WRITTEN = {'writes_above': 'sc_above', 'writes_by_link': 'sc_by_link'}
# With variables of the user that stay here.
UNHEARD = {'chain', 'ends', 'archives', 'installs', 'names_it', 'declares_it', 'asks_it', 'takes_all', 'shells', 'becomes', 'hears_tool', 'silent', 'probes', 'waits', 'finds'}
# Two small files of the system that nothing else needs. Their folder is too large to go along with one.
FOLDER = max((d for d in Path('/usr').glob('lib*/*-linux-gnu') if d.is_dir()), key=lambda d: len(os.listdir(d)), default=Path('/usr/lib64'))
SPARE = [str(f) for f in sorted(FOLDER.iterdir()) if f.is_file() and not f.is_symlink() and f.stat().st_size < 100_000 and os.access(f, os.R_OK)
         and not f.name.startswith(('lib', 'ld', 'crt', 'Scrt', 'Mcrt', 'gcrt', 'rcrt', 'grcrt'))]
SPARE += [str(f) for f in sorted(FOLDER.glob('lib*.a')) if f.stat().st_size < 100_000]
assert len(SPARE) > 2, FOLDER
MORE |= {'ends/names': f'{SPARE[0]}\n{SPARE[1]}\n', 'goes_on/names': f'{SPARE[2]}\n'}
FILES.clear()
DEPENDS.clear()
FILES['Cargo.toml'] = '[workspace]\nresolver = "2"\nmembers = ["*"]\nexclude = ["target", "odd", ".cargo", "m_broken"]\n'
# `Workspace` puts something of its own in here.
FILES['m_broken/file'] = ''
for name, text in SCRIPTS.items():
    end = '' if name in ('declares_it', 'becomes') else '\n    println!("cargo::rerun-if-changed=.");'
    FILES[f'{name}/build.rs'] = START + f'const NATIVE: &str = "{NATIVE}";\nfn main() {{\n{text}{end}\n}}\n'
    FILES[f'{name}/src/lib.rs'] = f'pub fn {name}() {{}}\n'
    DEPENDS[name] = {'after': ['native'], 'uses_vendor': ['vendors']}.get(name, [])


def outs(ws):
    """All that the scripts left: mode, kind and contents."""
    found = {}
    for f in (ws.root / 'target/debug/build').rglob('sc_*'):
        path = str(f.relative_to(ws.root / 'target/debug/build'))
        m = f.lstat()
        text = os.readlink(f) if f.is_symlink() else '' if f.is_dir() else hashlib.sha256(f.read_bytes()).hexdigest()
        # The time is the one of the run, but not one that is still to come.
        assert m.st_mtime <= time.time() + 0.1, path
        found[path] = stat.filemode(m.st_mode), text
    return found


def scripts(rows, phase):
    return {r['package'] for r in rows if r.get('phase') == phase}


def packages(names):
    return [w for n in names for w in ('-p', n)]


def received(folder, words):
    """Those of the words that are in a file of the service."""
    found = set()
    for f in Path(folder).rglob('*'):
        if f.is_file() and not f.is_symlink():
            text = f.read_bytes()
            found |= {w for w in words if w.encode() in text}
    return found


with tempfile.TemporaryDirectory(dir=os.environ.get('TMPDIR')) as top:
    top = Path(top).resolve()
    # As in a home that is closed to others.
    (top / 'private').mkdir(mode=0o700)
    worker = Path(shutil.copy2(worker, top / 'private/kiri'))
    ws = Workspace(top, worker, sdk, url, instance)
    for n in range(12):
        ws.write(f'../chain/{n}', str(n + 1) if n < 11 else 'end')
    for name, text in MORE.items():
        ws.write(name, text)
    (ws.root / 'odd/to_linked').symlink_to('../linked/data.txt')
    # Nobody may write to this one.
    (ws.root / 'linked/src').chmod(0o555)
    for n, (path, mode) in enumerate((('odd/kept/sub/y', 0o664), ('odd/kept/sub', 0o2750), ('odd/kept', 0o750),
                                      ('archives/own/sub/x', 0o755), ('archives/own/sub', 0o775), ('archives/own', 0o750))):
        (ws.root / path).chmod(mode)
        if path.endswith('sub'):
            (ws.root / path).with_name('link').symlink_to('sub')
            os.utime((ws.root / path).with_name('link'), (1e9, 1e9), follow_symlinks=False)
        os.utime(ws.root / path, (1.1e9 + n, 1.1e9 + n))
    # Whoever opens it waits for somebody to write.
    os.mkfifo(ws.root / 'pipes/pipe')
    for name, links in (('native', 'sc_n'), ('vendors', 'sc_v')):
        manifest = ws.root / name / 'Cargo.toml'
        manifest.write_text(manifest.read_text().replace('[dependencies]', f'links = "{links}"\n[dependencies]'))
    ws.write('../out/vendor/v.h', '')
    ws.write('../out/private/key', TOKEN)
    (top / 'out/private/key').chmod(0o600)
    (top / 'closed_to_all').mkdir(mode=0)
    ws.write('../cargo/registry/src/index/far-1.0.0/Cargo.toml', '')
    for n in range(12):
        ws.write(f'../cargo/registry/src/index/far-1.0.0/src/{n}', str(n + 1) if n < 11 else 'end')
    (top / 'bin').mkdir()

    def tool(says):
        (top / 'bin/make').write_text(f'#!/bin/sh\necho {says}\n')
        (top / 'bin/make').chmod(0o755)
        time.sleep(2.1)
    tool('one')
    path = {'PATH': f'{sdk}:{top}/bin:/usr/bin:/bin'}

    facts = {}

    def same(names, here, late=False, **more):
        """These build alike without Kiri, on workers and from the store. Scripts in `here` run here."""
        only, more = packages(names), path | more
        code, messages, _, _ = ws.build(only=only, **more)
        assert code == 0, messages
        left = outs(ws)
        code, remote_messages, _, rows = ws.build(remote=True, only=only, **more)
        other = set(messages) ^ set(remote_messages)
        assert code == 0 and not other, (other, reasons(rows))
        got = outs(ws)
        assert all((ws.root / 'target/debug' / f).exists() for n, f in WRITTEN.items() if n in names), reasons(rows)
        assert got == left, ({k: (left.get(k), got.get(k)) for k in left | got if left.get(k) != got.get(k)}, reasons(rows))
        declined, there = scripts(rows, 'script_remote_declined'), scripts(rows, 'script_remote')
        assert there | declined == set(names) and not there & declined, reasons(rows)
        assert declined == here, (declined ^ here, reasons(rows))
        told = {r['package']: r['reason'] for r in rows if r['phase'] == 'script_remote_declined'}
        rounds = {r['package']: r.get('rounds', r['remote_ms']) for r in rows if r['phase'] in ('script_remote', 'script_remote_declined')}
        facts.update({r['package']: r for r in rows if r['phase'] == 'script_remote'})
        code, local_messages, _, rows = ws.build(remote=False, only=only, **more)
        assert code == 0 and set(local_messages) == set(messages) and outs(ws) == left, local_messages
        assert scripts(rows, 'script_hit') >= there, (there - scripts(rows, 'script_hit'), reasons(rows))
        return messages, told, rounds

    def renew(names):
        for name in names:
            new = f'#[used]\nstatic NEW: [u8; 36] = *b"{uuid.uuid4()}";\n'
            ws.write(f'{name}/build.rs', FILES[f'{name}/build.rs'] + new)
        time.sleep(2.1)

    if (top / 'closed_to_all').stat().st_uid == 0:
        HERE.discard('closed')
    messages, told, rounds = same(SCRIPTS, HERE)
    for folder in kept_in:
        assert not received(folder, {TOKEN}), 'the service has the private file'
    assert rounds['works'] < 8000, rounds
    ends, goes_on = facts['ends'], facts['goes_on']
    # Without an end, the second run takes 8 s.
    assert (ends['rounds'], ends['ended']) == (3, 1) and ends['command_ms'] < 4000, ends
    assert (goes_on['rounds'], goes_on['ended']) == (2, 0), goes_on
    # Names of folders go only from what packages install, and only if a script has looked there.
    for folder in kept_in:
        lists = [f.read_bytes() for f in Path(folder).rglob('*') if f.is_file() and not f.is_symlink() and f.stat().st_size < 2_000_000]
        lines = [line.split(b'\0') for text in lists if text[:1] == b'/' for line in text.split(b'\n')]
        # Another list has whole paths.
        listed = {d for d, *names in lines if names and not any(b'/' in n for n in names)}
        assert str(FOLDER).encode() in listed, 'the names of this folder were not sent'
        # `ls` in a package lists that too, but the home and `/etc` were only looked into.
        others = {d for d in listed if not d.startswith((b'/usr', b'/lib', bytes(top.parent) + b'/')) or d == bytes(top)}
        assert not others, others
    words = {'chain': 'it lacked files in ', 'writes_above': 'writes to', 'writes_by_link': 'writes to', 'works': '/proc/cpuinfo', 'copies_system': 'nobody may write', 'leaves': 'goes on', 'writes': 'writes to', 'closed': 'may not look', 'tuned': 'processor', 'tuned_by_file': 'processor',
             'host': '/proc/cpuinfo', 'first': '/comm', 'group': 'how much of the machine', 'lists_more': 'lists'}
    for name in HERE:
        assert words[name] in told[name], (name, told[name])

    # Values of the user stay here, and so does whoever may read one, declared or not. Also with the
    # beginning of a name that compilers read, or from Cargo's settings.
    marker = str(uuid.uuid4())
    secret = {'SC_FLAG': 'on', 'SC_LATER': 'later', 'SC_TOKEN': TOKEN, 'CC_TOKEN': TOKEN, 'LD_KEY': TOKEN, 'AS_KEY': TOKEN,
              'CARGO_REGISTRY_TOKEN': TOKEN, 'HTTPS_PROXY': f'http://{TOKEN}@localhost'}
    renew(SCRIPTS)
    ws.write('copies/data.txt', marker)
    time.sleep(2.1)
    _, told, _ = same(SCRIPTS, HERE | UNHEARD, **secret)
    assert TOKEN not in str(told)
    for name, variable in (('declares_it', 'SC_TOKEN'), ('asks_it', 'SC_TOKEN'), ('hears_tool', 'SC_LATER'), ('probes', 'SC_FLAG')):
        assert variable in told[name], told[name]
    for folder in kept_in:
        found = received(folder, {marker, TOKEN})
        assert found == {marker}, f'the service has the token: {TOKEN in found}'

    # What a user's settings say reaches a C compiler, for this target only.
    host = re.search(r'host: (.*)', subprocess.run([sdk / 'rustc', '-vV'], capture_output=True, text=True).stdout)[1]
    renew(['native', 'jobs'])
    same(['native', 'jobs'], set(), **{f'CFLAGS_{host.replace("-", "_")}': '-O2', 'CARGO_BUILD_JOBS': '3'})

    # Programs with something in front of them.
    library = top / 'front.so'
    (top / 'front.c').write_text('int sc_front;\n')
    subprocess.run(['cc', '-shared', '-fPIC', '-o', library, top / 'front.c'], check=True)
    renew(['native'])
    _, told, _ = same(['native'], {'native'}, LD_PRELOAD=str(library))
    assert 'LD_PRELOAD' in told['native'], told

    # rustup's own rustc, which starts the one of a toolchain.
    proxy = shutil.which('rustup')
    proxy = proxy and Path(proxy).with_name('rustc')
    if proxy and proxy.exists():
        homes = subprocess.run([proxy.with_name('rustup'), 'show', 'home'], capture_output=True, text=True).stdout.strip()
        proxied = {'RUSTC': str(proxy), 'RUSTUP_HOME': homes, 'RUSTUP_TOOLCHAIN': sdk.parent.name}
        # It has run here before, faster than a second attempt would be. So a later build has all files.
        for _ in range(4):
            renew(['probes'])
            code, messages, _, _ = ws.build(remote=True, only=packages(['probes']), **path | proxied)
            assert code == 0, messages
        renew(['probes'])
        same(['probes'], set(), **proxied)
    else:
        print('no rustup here, so its rustc is not tried', file=sys.stderr)

    # What it lacked is known the next time, and a run that is slower than here ends.
    for _ in range(4):
        renew(['chain'])
        time.sleep(2.1)
        code, messages, _, rows = ws.build(remote=True, only=packages(['chain']))
        assert code == 0, messages
        told, = (r for r in rows if r.get('package') == 'chain' and r['phase'].startswith('script_remote'))
        if told['phase'] == 'script_remote':
            break
        assert 'in 1 runs' in told['reason'], told
    assert told['phase'] == 'script_remote' and told['rounds'] == 1, told
    # And one that no worker can run is not sent every time.
    for again in (False, True):
        renew(['first'])
        _, told, _ = same(['first'], {'first'})
        assert '/comm' in told['first'] and told['first'].startswith('not tried again yet: ') >= again, told

    # Cargo's home in the project, in the package itself, and with a secret in its settings.
    ws.write('.env', aside := str(uuid.uuid4()))
    for home, secret, here in (('.cargo', '', set()), ('home/.cargo', '', set()), ('.cargo', f'[registry]\ntoken = "{TOKEN}"\n', {'home'})):
        ws.write(f'{home}/note', 'note')
        ws.write(f'{home}/credentials.toml', f'[registry]\ntoken = "{TOKEN}"\n')
        ws.write(f'{home}/config.toml', '[net]\nretry = 3\n' + secret)
        renew(['home'])
        same(['home'], here, CARGO_HOME=str(ws.root / home))
        shutil.rmtree(ws.root / home)
        for folder in kept_in:
            found = received(folder, {TOKEN, aside})
            assert not found, f'the service has the token: {TOKEN in found}, another file: {aside in found}'

    # Edits: each result is a new one, and an old one comes back with the old input.
    only = packages(['native', 'finds', 'lists'])
    def built(**more):
        code, messages, _, rows = ws.build(remote=True, only=only, **path)
        assert code == 0, messages
        return outs(ws), messages, scripts(rows, 'script_remote'), scripts(rows, 'script_hit')
    before, messages, _, _ = built()
    ws.write('native/n.h', '#define N 41\n')
    tool('two')
    ws.write('lists/many/new', '')
    time.sleep(2.1)
    after, new_messages, there, _ = built()
    assert there == {'native', 'finds', 'lists'}, there
    objects = [{k: v for k, v in o.items() if k.endswith('sc_n.o')} for o in (before, after)]
    assert objects[0] != objects[1], objects
    assert any('two' in m for m in new_messages) and any('new' in m for m in new_messages), new_messages
    ws.write('native/n.h', '#define N 40\n')
    tool('one')
    (ws.root / 'lists/many/new').unlink()
    time.sleep(2.1)
    again, old_messages, there, hits = built()
    assert (again, old_messages) == (before, messages) and not there and hits == {'native', 'finds', 'lists'}, (there, hits)

    # What a script asked for on the worker is in its key, although it did not tell Cargo.
    only = packages(['asks_it'])
    renew(['asks_it'])
    for more, want in (({}, 'script_remote'), ({'SC_TOKEN': 'x'}, 'script_remote_declined'), ({}, 'script_hit')):
        code, messages, _, rows = ws.build(remote=True, only=only, **more)
        assert code == 0 and any(str(bool(more)).lower() in m for m in messages), messages
        assert scripts(rows, want) == {'asks_it'}, (want, reasons(rows))

    # What an earlier run left is in OUT_DIR here, and not there. And what came from a worker can
    # be written over.
    renew(['copies'])
    env = {'PATH': f'{sdk}:/usr/bin:/bin', 'HOME': str(top), 'LC_ALL': 'C', 'CARGO_HOME': str(top / 'cargo'), 'TMPDIR': str(top),
           'RUSTC': str(sdk / 'rustc'), 'CARGO_INCREMENTAL': '0', 'CARGO_PROFILE_DEV_SPLIT_DEBUGINFO': 'off'}
    code, messages, _, rows = ws.build(remote=True, only=packages(['copies']))
    assert code == 0 and scripts(rows, 'script_remote') == {'copies'}, (messages, reasons(rows))
    kiri = {'RUSTC_WRAPPER': str(worker), 'KIRI_STORE_URL': url, 'KIRI_STORE_INSTANCE': instance, 'KIRI_REMOTE': 'on',
            'KIRI_NATIVE_METRICS': str(top / 'later')}
    for more, text in (({}, 'plain'), (kiri, 'kiri')):
        ws.write('copies/data.txt', text)
        time.sleep(2.1)
        done = subprocess.run([sdk / 'cargo', 'build', '--offline', '-p', 'copies'], cwd=ws.root, env=env | more,
                              capture_output=True, text=True)
        assert done.returncode == 0, done.stderr
        copy, = (ws.root / 'target/debug/build').rglob('sc_copy')
        assert copy.read_text() == text
    until = time.monotonic() + 60
    while '"phase":"session"' not in (told := (top / 'later').read_text()):
        assert time.monotonic() < until, told
        time.sleep(0.1)
    assert 'script_remote' not in told, told

print(f'remote scripts: {len(SCRIPTS) - len(HERE)} kinds run on workers as with plain Cargo and are restored, '
      f'{len(HERE)} run here; runs that each took: {dict(sorted(rounds.items()))}')
