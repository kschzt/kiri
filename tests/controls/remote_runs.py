#!/usr/bin/env python3
"""Build a small workspace on a REAPI service and compare it with plain Cargo.

    remote_runs.py WORKER SDK_BIN grpc://HOST:PORT INSTANCE [URL [FOLDER [SINGLE [FOREIGN]]]]

Every compile must run remotely, make the bytes of a plain build and be restored by a local build,
unless a worker could give another result. Build scripts run here. URL is a service without workers. FOLDER is where the service
keeps what it receives: no value of a user's variable may be in it. SINGLE is a service whose only
worker takes one action at a time and has the property kind=single, FOREIGN one with a worker that
cannot start programs of this machine. `kiri` must be beside WORKER. SDK_BIN holds the real rustc
and cargo of one toolchain. The service needs none, and no C toolchain either.
"""
import hashlib
import json
import os
import re
import shutil
import signal
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from machine import QUICK, SLOW
from remote_workspace import (ASKS, FILES, HERE, LIBRARIES, LINKS, MANY, READ, TOKEN, Workspace, crates, output, reasons,
                              told)

worker, sdk = (Path(p).resolve(strict=True) for p in sys.argv[1:3])
url, instance = sys.argv[3:5]
idle, kept_in, single, foreign = (sys.argv[n:n + 1] for n in range(5, 9))


class Relay(socketserver.ThreadingTCPServer):
    """Stands in front of a service and stops passing anything on while an action runs. With `most` it
    breaks each connection after so many bytes from the service, which take three seconds, and calls `then`. With `speed` so many
    bytes a second come from the service."""
    daemon_threads = allow_reuse_address = True

    def __init__(self, behind, most=None, then=None, speed=None):
        super().__init__(('127.0.0.1', 0), None)
        self.speed = speed or most and most / 3
        self.behind, self.url = behind, f'grpc://127.0.0.1:{self.server_address[1]}'
        self.silent, self.last, self.passed = False, time.monotonic(), 0
        self.most, self.then, self.broken = most, then, 0
        threading.Thread(target=self.serve_forever, daemon=True).start()
        threading.Thread(target=self.watch, daemon=True).start()

    def watch(self):
        # Only a long action, or the end of the build, leaves the line quiet.
        while not self.silent:
            time.sleep(0.1)
            self.silent = not self.speed and self.passed > 100_000 and time.monotonic() - self.last > 4

    def finish_request(self, client, _):
        kind, _, at = self.behind.partition('://')
        if kind == 'reapi+unix':
            server = socket.socket(socket.AF_UNIX)
            server.connect(at)
        else:
            host, port = at.rsplit(':', 1)
            server = socket.create_connection((host, int(port)))
        back = threading.Thread(target=self.copy, args=(server, client, self.most, self.speed), daemon=True)
        back.start()
        self.copy(client, server)
        back.join()

    def copy(self, source, to, most=None, speed=None):
        came = 0
        try:
            while data := source.recv(1 << 16):
                came += len(data)
                if most and came > most:
                    self.then()
                    self.broken += 1
                    for s in (source, to):
                        s.shutdown(socket.SHUT_RDWR)
                    return
                if speed:
                    time.sleep(len(data) / speed)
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


def misleading(names, data):
    """An archive that is whole, with other code in an object that rustc reuses."""
    return subprocess.run(['zstd', '-1cq'], input=names + b'\n' + data.replace(STILL, STILL[::-1]), stdout=subprocess.PIPE, check=True).stdout


STILL = b'says the same after each edit'


class Killer(threading.Thread):
    """Kills the first process of a worker on this machine that starts `program` with these arguments."""
    def __init__(self, program, *args):
        super().__init__(daemon=True)
        self.program, self.args, self.killed, self.over = program, set(args), False, threading.Event()

    def run(self):
        while not self.killed and not self.over.wait(0.01):
            for p in Path('/proc').glob('[0-9]*/cmdline'):
                try:
                    first, *args = p.read_bytes().split(b'\0')
                    if first.endswith(self.program) and self.args <= {*args}:
                        os.kill(int(p.parent.name), signal.SIGKILL)
                        self.killed = True
                        break
                except OSError:
                    pass

    def __enter__(self):
        self.start()
        return self

    def __exit__(self, *_):
        self.over.set()
        self.join()


def damage(folder, how):
    """Change each state that the service and its worker keep. A service finds it by its old digest. Tells how many
    had code with STILL."""
    found = 0
    for f in filter(Path.is_file, Path(folder, 'with').rglob('*')):
        data = f.read_bytes()
        if not data.startswith(b'\x28\xb5\x2f\xfd'):
            continue
        data = subprocess.run(['zstd', '-dcq'], input=data, stdout=subprocess.PIPE, check=True).stdout
        names, _, data = data.partition(b'\n')
        if b'dep-graph.bin"' in names:
            found += STILL in data
            mode = f.stat().st_mode
            f.chmod(0o600)
            f.write_bytes(how(names, data))
            f.chmod(mode)
    return found


def garbled(names, data):
    """An archive that is whole, with a graph in which rustc loses its way."""
    at = 0
    for name, _, size, _ in (e['File'] for e in json.loads(names) if 'File' in e):
        if name.endswith('dep-graph.bin'):
            data = data[:at + size // 4] + b'\xff' * (size // 2) + data[at + size // 4 + size // 2:]
        at += size
    return subprocess.run(['zstd', '-1cq'], input=names + b'\n' + data, stdout=subprocess.PIPE, check=True).stdout


with tempfile.TemporaryDirectory(dir=os.environ.get('TMPDIR')) as top:
    ws = Workspace(Path(top).resolve(), worker, sdk, url, instance)
    expected = LIBRARIES | LINKS
    ws.compare()

    # Variables of the user, one of them from Cargo's settings. Whatever may read one runs
    # here, declared or not, and nobody is told the value.
    only = [w for n in ('flagged', 'asks', 'native') for w in ('-p', n)]
    only += ['--config', f'env.SC_SET="{TOKEN}"']
    secret = {'SC_FLAG': 'on', 'SC_TOKEN': TOKEN, 'SSH_PRIVATE_KEY': TOKEN, 'CARGO_SC': TOKEN,
              'CC_TEST_REPORTER_ID': TOKEN}
    marker = str(uuid.uuid4())
    for name in ('flagged/src/lib.rs', 'asks/src/lib.rs', 'native/src/lib.rs'):
        ws.write(name, FILES[name] + f'// {marker}\n')
    time.sleep(2.1)
    code, messages, plain, _ = ws.build(only=only, **secret)
    assert code == 0, messages
    code, remote_messages, remote, rows = ws.build(remote=True, only=only, **secret)
    assert code == 0 and remote_messages == messages, (remote_messages, messages, reasons(rows))
    assert remote == plain, reasons(rows)
    assert crates(rows, 'library_remote') == {'native'}, reasons(rows)
    assert crates(rows, 'library_remote_declined') == {'flagged', 'asks'}, reasons(rows)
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
    # In memory the names have another order than on a disk, where the worker has them.
    memory = os.environ.get('XDG_RUNTIME_DIR', f'/run/user/{os.getuid()}')
    assets = Path(tempfile.mkdtemp(dir=memory if os.access(memory, os.W_OK) else ws.top))
    for n in range(40):
        (assets / f'{n * 7919 % 101}').write_text('')
    ws.write('m_unsorted/build.rs', FILES['m_unsorted/build.rs'].replace('ASSETS', str(assets)))
    only = [w for n in (*(f'm_{n}' for n in ASKS), 'jobs', 'declares') for w in ('-p', n)]
    given = {'APP_MODE': 'on', 'APP_TOKEN': TOKEN, 'MAKEFLAGS': 'MODE=fast', 'LD_PRELOAD': 'libm.so.6'}
    for more in ({}, given):
        for name in only[1::2]:
            file = f'{name}/src/lib.rs'
            ws.write(file, FILES[file] + f'// {uuid.uuid4()}\n')
        ws.write('sees/src/lib.rs', FILES['sees/src/lib.rs'].replace('/dev/shm/NAME', str(shared)).replace('ASSETS', str(assets)))
        time.sleep(2.1)
        code, messages, plain, _ = ws.build(only=only, **more)
        assert code == 0, messages
        (ws.top / 'left').unlink()
        code, remote_messages, remote, rows = ws.build(remote=True, only=only, **more)
        assert code == 0 and remote_messages == messages, (remote_messages, messages)
        differ = sorted(n for n in plain | remote if plain.get(n) != remote.get(n))
        assert not differ, (differ, reasons(rows))
        assert (ws.top / 'left').exists()
        here = {f'm_{n}' for n in HERE | (READ if more else set())} | ({'jobs'} if more else set())
        assert crates(rows, 'library_remote_declined') == here, (
            crates(rows, 'library_remote_declined') ^ here, reasons(rows))
        code, local_messages, local, rows = ws.build(remote=False, only=only, **more)
        assert code == 0 and local_messages == messages and local == plain, set(messages) ^ set(local_messages)
    shared.unlink()
    shutil.rmtree(assets)
    listener.close()

    # What a macro gets from the program that it starts is stored as from here: an edit misses, and the
    # old text is found again.
    only = ('-p', 'm_located')
    text = (ws.root / 'm_located/src/lib.rs').read_text()
    for new, want in ((text, 'library_hit'), (text + 'pub const NEW: u8 = 1;\n', 'library_remote'), (text, 'library_hit')):
        ws.write('m_located/src/lib.rs', new)
        time.sleep(2.1)
        code, messages, _, rows = ws.build(remote=True, only=only)
        assert code == 0 and 'm_located' in crates(rows, want), (want, messages, reasons(rows))

    # Cargo reads the settings in its home, which can hold a token, and is not asked for its credentials.
    settings, credentials = ws.top / 'cargo/config.toml', ws.top / 'cargo/credentials.toml'
    credentials.write_text(f'[registry]\ntoken = "{TOKEN}"\n')
    for more, want in (('', 'library_remote'), (f'[registries.own]\ntoken = "{TOKEN}"\n', 'library_remote_declined')):
        settings.write_text('[net]\nretry = 3\n' + more)
        # It has run here before, faster than a second attempt would be. So the next build has the file.
        for _ in range(2):
            ws.renewed(['m_located'])
            code, messages, _, rows = ws.build(remote=True, only=only)
        assert code == 0 and 'm_located' in crates(rows, want), (want, messages, reasons(rows))
    settings.unlink()
    credentials.unlink()
    for folder in kept_in:
        assert not received(folder, {TOKEN}), 'the service has the token'

    # Variables that the project sets: a worker gets those from its own file, and no other value.
    # `asks` compiles SC_FLAG in. The script of `flagged` names both for a macro, which tells only how long
    # the second one is, so that no result has it.
    names, seen = {'asks', 'flagged'}, []

    def configured(flag, token, want, names=names, renew=False, settings=ws.root / '.cargo/config.toml', **more):
        settings.parent.mkdir(exist_ok=True)
        place = '{ value = "note.txt", relative = true }'
        settings.write_text(f'[env]\nSC_FLAG = "{flag}"\nSC_TOKEN = "{token}"\nSC_PLACE = {place}\n')
        only = [w for n in sorted(names) for w in ('-p', n)]
        if renew:
            # They have run here before, faster than a second attempt would be. So the next build has all.
            ws.renewed(sorted(names))
            assert ws.build(remote=True, only=only, **more)[0] == 0
            ws.renewed(sorted(names))
        time.sleep(2.1)
        code, messages, plain, _ = ws.build(only=only, **more)
        assert code == 0, messages
        code, remote_messages, remote, rows = ws.build(remote=True, only=only, **more)
        assert code == 0 and remote_messages == messages and remote == plain, (remote_messages, reasons(rows))
        shutil.rmtree(settings.parent)
        assert crates(rows, want) >= names, (want, reasons(rows))
        seen.append(remote)
        return [why for name, why in reasons(rows) if name in names and 'variable' in why]
    public = str(uuid.uuid4())
    configured('one', public, 'library_remote', renew=True)
    configured('two', public, 'library_remote')
    configured('one', public, 'library_hit')
    assert seen[0] == seen[2] != seen[1]
    # The user's own value counts more than the file's, and stays here. So does one from the user's settings.
    for given, more in ((public, {'SC_TOKEN': TOKEN}), (TOKEN, {'settings': ws.top / '.cargo/config.toml'})):
        why = configured('one', given, 'library_remote_declined', {'flagged'}, renew=True, **more)
        assert why and all('SC_' in w and TOKEN not in w for w in why), why
    for folder in kept_in:
        assert received(folder, {TOKEN, public}) == {public}, 'the service has the token'
    # What one project asked for outside of the system goes with no other command.
    unasked = str(uuid.uuid4())
    (ws.top / 'app.conf').write_text(unasked)
    ws.write('plain/src/part.rs', f'// {uuid.uuid4()}\n' + FILES['plain/src/part.rs'])
    time.sleep(2.1)
    code, messages, _, rows = ws.build(remote=True, only=('-p', 'plain'))
    assert code == 0 and crates(rows, 'library_remote') == {'plain'}, (messages, reasons(rows))
    for folder in kept_in:
        found = received(folder, {marker, TOKEN, unasked})
        assert found == {marker}, f'the service has the token: {TOKEN in found}, what nobody asked for: {unasked in found}'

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

    # A warning quotes a dependency that has no macro. Its source is sent once a worker looked for it.
    source = str(ws.root / 'plain/src/lib.rs')
    for lacked in ([[source]], []):
        only = ws.renewed(['quotes'])
        code, messages, _, _ = ws.build(only=only)
        assert code == 0 and any('pub struct Held' in l for l in messages), messages
        code, remote_messages, _, rows = ws.build(remote=True, only=only)
        assert code == 0 and remote_messages == messages, (remote_messages, messages)
        got = [r['lacked'] for r in rows if r['phase'] == 'library_remote' and r['crate'] == 'quotes']
        assert got == [lacked], (got, reasons(rows))
    # An error that quotes one comes home at once: what the worker said lacks that line.
    ws.write('quotes/src/lib.rs', 'pub fn wrong() { placed::place(1); }\n')
    time.sleep(2.1)
    only = ('-p', 'quotes')
    code, messages, _, _ = ws.build(only=only)
    assert code != 0 and any('pub fn place()' in l for l in messages), messages
    code, remote_messages, _, rows = ws.build(remote=True, only=only)
    assert code != 0 and remote_messages == messages, (remote_messages, messages)
    said = dict(reasons(rows)).get('quotes', '')
    assert said.startswith('it failed there') and 'pub fn place()' not in said, said

    # One more run is enough for a file that a dependency includes too, and for a library with all
    # that it loads. A build after an edit has the new contents.
    ws.chain(7)
    first = {'shares': str(ws.root / 'shares/src/../../shared.txt'), 'chained': str(ws.root / 'loads/../odd/chain/lib1.so')}
    said = {'shares': 'shared shared', 'chained': '7'}
    only = ('-p', 'shares', '-p', 'chained')
    for turn in range(2):
        code, messages, _, rows = ws.build(remote=True, only=only)
        assert code == 0 and {p: output(ws, p).strip() for p in said} == said, (turn, messages, reasons(rows))
        for name in said:
            got = [r['lacked'] for r in rows if r['phase'] == 'library_remote' and r['crate'] == name and r.get('lacked')]
            # Of the first, both the library and the program.
            assert turn or got == [[[first[name]]]] * (2 if name == 'shares' else 1), (name, got, reasons(rows))
        assert not crates(rows, 'library_remote_declined'), reasons(rows)
        ws.write('shared.txt', 'edited')
        ws.chain(8)
        time.sleep(2.1)
        said = {'shares': 'edited edited', 'chained': '8'}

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

    def project(name, crates):
        """A workspace beside the other one: its folder, and how to build and run its program."""
        ws.write(f'../{name}/Cargo.toml', f'[workspace]\nresolver = "2"\nmembers = {json.dumps([*crates])}\n')
        for crate, deps in crates.items():
            deps = ''.join(f'{d} = {{ path = "../{d}" }}\n' for d in deps)
            ws.write(f'../{name}/{crate}/Cargo.toml', f'[package]\nname = "{crate}"\nversion = "0.1.0"\nedition = "2021"\n'
                     f'[dependencies]\n{deps}' + ('[lib]\nproc-macro = true\n' if crate == 'mac' else ''))

        def build(remote=None, **more):
            time.sleep(2.1)
            code, messages, _, rows = ws.build(remote=remote, only=('--manifest-path', f'../{name}/Cargo.toml'),
                                               CARGO_TARGET_DIR=str(ws.root / 'target'), **more)
            assert code == 0, (name, messages, reasons(rows))
            return subprocess.run([ws.root / 'target/debug/user'], capture_output=True, text=True, check=True).stdout, rows
        return ws.top / name, build

    # A worker may share its files with later actions. A macro tries to change some, but only there, and the
    # next one still reads what is here. Of a source it also sees the mode and the time, and so does a
    # build script of a compiler that is no part of the system.
    at, build = project('shares', {'mac': (), 'dep': (), 'user': ('dep', 'mac')})
    ws.write('../shares/mac/src/lib.rs', """use std::{env, fs, io::Write, os::unix::fs::{MetadataExt, PermissionsExt}, path::Path};
#[proc_macro]
pub fn seen(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let own = env::var("CARGO_MANIFEST_DIR").unwrap();
    let asked = fs::read_to_string(Path::new(&own).join("asked")).unwrap();
    let (what, p) = asked.split_once(' ').unwrap();
    // Then the worker has its name, and nothing in it.
    let beside = if p.ends_with("version") { fs::read_dir(Path::new(p).parent().unwrap()).unwrap().count() } else { 0 };
    let library = env::args().find_map(|a| a.strip_prefix("dep=").map(str::to_owned)).unwrap();
    let p = if p == "library" { library } else { p.to_owned() };
    if what == "change" && Path::new("/.kiri").exists() {
        let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o644));
        let _ = fs::OpenOptions::new().append(true).open(&p).and_then(|mut f| f.write_all(b" "));
    }
    let m = fs::metadata(&p).unwrap();
    let more = if p.ends_with(".rs") { format!("{:o} {}", m.mode(), m.mtime()) } else { String::new() };
    format!("{:?}", format!("{} {beside} {more}", fs::read(&p).unwrap().len())).parse().unwrap()
}
""")
    ws.write('../shares/dep/src/lib.rs', f'#[macro_export]\nmacro_rules! one {{ () => {{ 1 }} }} // {uuid.uuid4()}\n')
    ws.write('../shares/user/build.rs', 'use std::{env, fs, os::unix::fs::MetadataExt, process::Command};\nfn main() {\n'
             '    let cc = env::var("CC").unwrap();\n    assert!(Command::new(&cc).status().unwrap().success());\n'
             '    let m = fs::metadata(&cc).unwrap();\n    println!("cargo::rerun-if-env-changed=CC");\n'
             f'    println!("cargo::rustc-env=CC_SEEN={{:o}} {{}}", m.mode(), m.mtime()); // {uuid.uuid4()}\n}}\n'
             f'#[used]\nstatic NEW: [u8; 36] = *b"{uuid.uuid4()}";\n')
    cc = at / 'cc'
    shutil.copyfile('/bin/true', cc)
    cc.chmod(0o751)
    source = at / 'dep/src/lib.rs'
    for p in cc, source:
        os.utime(p, (10**9, 10**9))
    toolchain = sdk.parent / 'lib/rustlib'
    for p in source, toolchain / 'components', toolchain / 'rust-installer-version', 'library':
        for what in 'change', 'look':
            ws.write('../shares/user/asked', f'{what} {p}')
            ws.write('../shares/user/src/main.rs', f'// {uuid.uuid4()}\nfn main() {{\n'
                     '    println!("{} {} {}", dep::one!(), mac::seen!(), env!("CC_SEEN"));\n}\n')
            said, _ = build(CC=str(cc))
            # As from another machine: this one does not soon try again what did not work.
            got, rows = build(remote=True, CC=str(cc), XDG_CACHE_HOME=str(ws.top / uuid.uuid4().hex))
            assert got == said, (what, p, got, said, reasons(rows))
            assert ('user' in crates(rows, 'library_remote')) == (what == 'look'), (what, p, reasons(rows))
            # What the service keeps under a digest still has it.
            here = (ws.root / 'target').rglob('libdep-*.r*') if p == 'library' else [p]
            for digest in {hashlib.sha256(f.read_bytes()).hexdigest() for f in here} if kept_in else ():
                kept = [f for f in Path(kept_in[0]).rglob(f'*{digest}*') if f.is_file()]
                assert kept and all(hashlib.sha256(f.read_bytes()).hexdigest() == digest for f in kept), (what, p, kept)

    # So may a linker of the user's own, here in a command without macros.
    at, build = project('links', {'dep': (), 'user': ('dep',)})
    ws.write('../links/dep/src/lib.rs', f'pub fn it() -> u32 {{ 1 }} // {uuid.uuid4()}\n')
    ws.write('../links/user/src/main.rs', 'fn main() { println!("{}", dep::it()); }\n')
    ws.write('../links/cc.c', """#include <fcntl.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>
int main(int n, char **v) {
    for (int i = 1; i < n && !access("/.kiri/kiri", F_OK); i++)
        if (strstr(v[i], ".rlib")) {
            chmod(v[i], 0644);
            int f = open(v[i], O_WRONLY | O_APPEND);
            if (f >= 0) { write(f, " ", 1); close(f); }
        }
    v[0] = "/usr/bin/cc";
    return execv(v[0], v);
}
""")
    linker = at / 'cc'
    subprocess.run(['cc', '-o', linker, at / 'cc.c'], check=True)
    for flags in {'RUSTFLAGS': f'-Clinker={linker}'}, {}:
        ws.write('../links/user/src/main.rs', f'fn main() {{ println!("{{}}", dep::it()); }} // {uuid.uuid4()}\n')
        said, rows = build(True, **flags)
        assert said == '1\n' and ('user' in crates(rows, 'library_remote')) == (not flags), (said, flags, reasons(rows))
        libraries = [*(ws.root / 'target').rglob('libdep-*.rlib'), *(sdk.parent / 'lib/rustlib').glob('*/lib/libstd-*.rlib')]
        assert len(libraries) > 1, libraries
        for f in libraries:
            digest = hashlib.sha256(f.read_bytes()).hexdigest()
            kept = [k for folder in kept_in for k in Path(folder).rglob(f'*{digest}*') if k.is_file()]
            assert bool(kept) == bool(kept_in) and all(hashlib.sha256(k.read_bytes()).hexdigest() == digest for k in kept), (flags, f, kept)
    # Code that is reused from state names the .dwo file of the compile that made it, however long ago. In
    # an empty target the worker puts it there, and it comes home.
    at, build = project('apart', {'low': (), 'user': ('low',)})
    ws.write('../apart/user/src/main.rs', 'fn main() { println!("{}", low::a::it() + low::b::it() + low::c::it()); }\n')
    ws.write('../apart/low/src/lib.rs', f'pub mod a; pub mod b; pub mod c; // {uuid.uuid4()}\n' + ''.join(SLOW % (f'LONG{i}', i) for i in range(8)))
    parts = dict.fromkeys('abc', 1)
    for i, edited_part in enumerate('abcbc'):
        parts[edited_part] = 10 * i + 1
        for n, value in parts.items():
            ws.write(f'../apart/low/src/{n}.rs', f'pub fn it() -> i32 {{ {value} }}\n' + QUICK % ('EDIT', value))
        said, rows = build(True, incremental=True, split='unpacked')
        named = {Path(os.fsdecode(n)) for n in re.findall(rb'/[^\0]*?\.dwo(?=\0)', (ws.root / 'target/debug/user').read_bytes())}
        named = {n for n in named if ws.root / 'target' in n.parents}
        there = [r['state'] for r in rows if r.get('crate') == 'low' and r['phase'] == 'library_remote']
        assert said == f'{sum(parts.values())}\n' and len(there) == 1 and bool(there[0]) == (i > 0), (i, said, there, reasons(rows))
        assert named and all(n.exists() for n in named), (i, [n.name for n in named if not n.exists()])

    # What comes from a worker has the modes that it gets here, also once it is restored, and so have the
    # files of a build script and of rustc's state.
    at, build = project('modes', {'user': ()})
    ws.write('../modes/user/build.rs', """use std::{env, fs, os::unix::fs::PermissionsExt, path::PathBuf};
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let made = PathBuf::from(env::var("OUT_DIR").unwrap()).join("folder");
    fs::create_dir(&made).unwrap();
    fs::write(made.join("as-usual"), "").unwrap();
    fs::write(made.join("chosen"), "").unwrap();
    fs::set_permissions(made.join("chosen"), fs::Permissions::from_mode(0o751)).unwrap();
}
""")
    def modes():
        """Of all that rustc and the script made, by the name without its random parts."""
        found = {}
        for f in (ws.root / 'target/debug').rglob('*'):
            name = f.name.split('.')[0].split('-')[0]
            state = 'incremental' in f.parts
            if not f.is_symlink() and f.is_file() and '.fingerprint' not in f.parts and (state or f.suffix not in ('.lock', '.program')):
                found.setdefault('state' if state else name + f.suffix, set()).add(f'{f.stat().st_mode & 0o7777:o}')
        found['folder'] = {f'{f.stat().st_mode & 0o7777:o}' for f in (ws.root / 'target/debug/build').rglob('folder')}
        return found
    for mask in 0o077, 0o002:
        def new(x):
            ws.write('../modes/user/src/main.rs', f'fn main() {{ println!("{{}} {x}", user::LONG0 > 0); }} // {uuid.uuid4()}\n')
            ws.write('../modes/user/src/lib.rs', f'pub const NEW: &str = "{uuid.uuid4()}";\n' + ''.join(SLOW % (f'LONG{i}', i) for i in range(8)))
        ws.write('../modes/user/build.rs', (at / 'user/build.rs').read_text() + f'#[used]\nstatic NEW{mask}: [u8; 36] = *b"{uuid.uuid4()}";\n')
        before = os.umask(mask)
        try:
            new(1)
            build(incremental=True, split='unpacked')
            plain = modes()
            assert f'{0o666 & ~mask:o}' in plain['state'] and plain['user'] == {f'{0o777 & ~mask:o}'} and len(plain['folder']) == 1, plain
            for remote in True, False:
                _, rows = build(remote, incremental=True, split='unpacked', XDG_CACHE_HOME=str(ws.top / uuid.uuid4().hex))
                there = modes()
                assert {k: v for k, v in there.items() if k != 'state'} == {k: v for k, v in plain.items() if k != 'state'}, (oct(mask), remote, there, plain, reasons(rows))
                assert crates(rows, 'library_remote' if remote else 'library_hit') >= {'user'}, reasons(rows)
                assert remote or 'user' in {r.get('package') for r in rows if r['phase'] == 'script_hit'}, rows
            new(2)
            _, rows = build(False, incremental=True, split='unpacked', XDG_CACHE_HOME=str(ws.top / uuid.uuid4().hex))
            assert 'user' in crates(rows, 'state_loaded') and modes()['state'] == plain['state'], (modes(), reasons(rows))
        finally:
            os.umask(before)

    # What a command names itself goes to the worker, also if only this user can read it: libraries, a macro and
    # the program of a script, whether they were made there or here.
    at, build = project('masked', {'low': (), 'mid': ('low',), 'mac': (), 'user': ('low', 'mid', 'mac')})
    for crate, more in ('mid', ''), ('user', '[build-dependencies]\nlow = { path = "../low" }\n'):
        ws.write(f'../masked/{crate}/Cargo.toml', (at / crate / 'Cargo.toml').read_text().replace('name = "mid"', 'name = "mid"\nlinks = "mid"') + more)
    def fresh(name, text):
        ws.write(f'../masked/{name}', f'{text}\n#[used]\nstatic NEW: [u8; 36] = *b"{uuid.uuid4()}";\n')
    def user():
        fresh('user/src/lib.rs', 'include!(concat!(env!("OUT_DIR"), "/made.rs"));\npub fn all() -> u32 { low::one() + mid::two() + mac::three!() + MADE }')
        fresh('user/src/main.rs', 'fn main() { println!("{}", user::all() + mac::three!()); }')
    def everything():
        fresh('low/src/lib.rs', 'pub fn one() -> u32 { 1 }')
        fresh('mid/src/lib.rs', 'pub fn two() -> u32 { low::one() + 1 }')
        ws.write('../masked/mac/src/lib.rs', '#[proc_macro]\npub fn three(_: proc_macro::TokenStream) -> proc_macro::TokenStream { "3".parse().unwrap() }\n'
                 f'// {uuid.uuid4()}\n')
        fresh('mid/build.rs', """fn main() {
    let at = std::env::var("OUT_DIR").unwrap() + "/given";
    std::fs::write(&at, "4").unwrap();
    println!("cargo::rerun-if-changed=build.rs\\ncargo::metadata=given={at}");
}""")
        fresh('user/build.rs', """fn main() {
    println!("cargo::rerun-if-changed=build.rs\\ncargo::rerun-if-env-changed=APP_MODE");
    let given = std::fs::read_to_string(std::env::var("DEP_MID_GIVEN").unwrap()).unwrap();
    let made = std::env::var("OUT_DIR").unwrap() + "/made.rs";
    std::fs::write(made, format!("const MADE: u32 = {given} * {};", low::one())).unwrap();
}""")
        user()
    def here(rows):
        return [r for r in rows if r['phase'].endswith(('_declined', '_local'))]
    for mask in 0o077, 0o002:
        before = os.umask(mask)
        try:
            everything()
            said, rows = build(True, incremental=True)
            assert said == '13\n' and not here(rows), (oct(mask), said, here(rows))
            assert crates(rows, 'library_remote') >= {'low', 'mid', 'mac', 'user', 'build_script_build'}, reasons(rows)
            assert {r.get('package') for r in rows if r['phase'] == 'script_remote'} == {'mid', 'user'}, rows
            user()
            said, rows = build(True, incremental=True)
            assert said == '13\n' and not here(rows) and crates(rows, 'library_remote') == {'user'}, (oct(mask), said, here(rows))
            everything()
            build(False)
            user()
            for made in (ws.root / 'target/debug/build').rglob('made.rs'):
                made.unlink()
            said, rows = build(True, APP_MODE=oct(mask))
            assert said == '13\n' and not here(rows) and crates(rows, 'library_remote') == {'user'}, (oct(mask), said, here(rows))
            assert {r.get('package') for r in rows if r['phase'] == 'script_remote'} == {'user'}, rows
        finally:
            os.umask(before)

    # A library gets lost on the way home. The compile runs again, on this machine, and what comes out has another
    # crate hash: a macro gives something new each time, or the source was edited. Nobody may have seen
    # the metadata of the first one.
    at, build = project('anew', {'mac': (), 'low': ('mac',), 'mid': ('low',), 'user': ('low', 'mid')})
    ws.write('../anew/mac/src/lib.rs', '#[proc_macro]\npub fn now(_: proc_macro::TokenStream) -> proc_macro::TokenStream {\n'
             '    let t = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();\n    format!("{t}u128").parse().unwrap()\n}\n')
    ws.write('../anew/mid/src/lib.rs', 'pub fn id() -> u128 { low::ID }\n')
    ws.write('../anew/user/src/main.rs', 'fn main() { println!("{}", low::id() == mid::id()); }\n')
    (at / 'large').write_bytes(os.urandom(40 << 20))

    def low(value):
        # In the library only. The metadata would have what `include_bytes` reads.
        ws.write('../anew/low/src/lib.rs', f'// {uuid.uuid4()}\npub const ID: u128 = {value};\n'
                 f'std::arch::global_asm!(".pushsection .rodata", ".incbin \\"{at}/large\\"", ".popsection");\n'
                 'pub fn id() -> u128 { ID }\n')
    for value, edit in ('mac::now!()', lambda: None), ('1', lambda: low('2')):
        low(value)
        with Relay(url, most=8 << 20, then=edit) as relay:
            said, rows = build(remote=True, url=relay.url)
        assert said == 'true\n' and relay.broken and 'low' in crates(rows, 'library_remote_declined'), (value, said, reasons(rows))

    # A linker that is a script may read a variable that stays here. Nothing that links is even tried.
    script = ws.top / 'linker'
    script.write_text('#!/bin/sh\nexec cc "$@"\n')
    script.chmod(0o755)
    flags = {'RUSTFLAGS': f'-Clinker={script}'}
    code, messages, plain, _ = ws.build(**flags)
    assert code == 0, messages
    code, remote_messages, remote, rows = ws.build(remote=True, **flags)
    assert code == 0 and remote_messages == messages and remote == plain, (remote_messages, reasons(rows))
    assert crates(rows, 'library_remote') == LIBRARIES, reasons(rows)
    home = {r['crate']: r['reason'] for r in rows if r.get('phase') == 'library_remote_declined'}
    assert home == dict.fromkeys(LINKS, 'the linker is a script, which may read any variable'), home
    code, _, local, rows = ws.build(remote=False, **flags)
    assert code == 0 and local == plain and crates(rows, 'library_hit') == expected, reasons(rows)

    # One that is a static program, which nobody hears, and that uses the system's folder for what
    # is gone again. `app` also uses a macro, which could start anything.
    (ws.top / 'static').mkdir()
    (ws.top / 'static/cc.c').write_text('#include <sys/wait.h>\n#include <unistd.h>\nint main(int n, char **v) {\n    int s = 1, p = fork();\n'
                                        '    v[0] = "/usr/bin/cc";\n    if (!p) return execv(v[0], v);\n    waitpid(p, &s, 0);\n    return s != 0;\n}\n')
    subprocess.run(['cc', '-static', '-o', ws.top / 'static/cc', ws.top / 'static/cc.c'], check=True)
    flags = {'RUSTFLAGS': f'-Clinker={ws.top}/static/cc', 'TMPDIR': None, 'SC_UNREAD': 'x'}
    code, messages, plain, _ = ws.build(**flags)
    assert code == 0, messages
    code, remote_messages, remote, rows = ws.build(remote=True, **flags)
    assert code == 0 and remote_messages == messages and remote == plain, (remote_messages, reasons(rows))
    assert crates(rows, 'library_remote') >= {'derives', 'app'}, reasons(rows)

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
    # Clippy looks for the manifest where it runs, also in a crate without dependencies.
    lacked = [r['lacked'] for r in rows if r.get('lacked')]
    assert 'Cargo.toml' not in str(lacked), lacked
    code, local_messages, _, rows = ws.build(remote=False, what=('clippy',), only=lint)
    assert code == 0 and local_messages == messages, local_messages
    assert crates(rows, 'library_hit') >= checked, reasons(rows)

    # A worker goes on from the state that this machine stored, and this machine from a worker's.
    # The state of a compile that takes only a moment is not stored, so this one takes seconds.
    slow = FILES['sleeps/src/lib.rs'].replace('9_000_000', '1_500_000')
    def edited(x, **more):
        ws.write('plain/src/part.rs', f'pub const X: i32 = {x}; // {uuid.uuid4()}\n{slow}')
        time.sleep(2.1)
        code, messages, made, rows = ws.build(incremental=True, **more)
        assert code == 0 and output(ws).startswith(f'{x} '), messages
        return made, rows, [r for r in rows if r.get('crate') == 'plain' and r['phase'] == 'library_remote']
    _, rows, _ = edited(6, remote=False)
    assert 'plain' in crates(rows, 'state_stored'), reasons(rows)
    _, rows, there = edited(7, remote=True)
    assert [r['state']['changed_files'] for r in there] == [1], (there, reasons(rows))
    warm = there[0]['command_ms']
    assert not crates(rows, 'state_loaded'), reasons(rows)
    # With another command there is no state yet.
    flags = {'RUSTFLAGS': '--cfg another'}
    _, rows, there = edited(8, remote=True, **flags)
    cold = there[0]['command_ms']
    assert [r['state'] for r in there] == [None] and 2 * warm < cold, (warm, there)
    assert 'plain' in crates(rows, 'state_stored'), reasons(rows)
    code, messages, plain, _ = ws.build(incremental=True, **flags)
    code, remote_messages, local, rows = ws.build(remote=False, incremental=True, **flags)
    # The names of the objects in a library have a part that rustc chooses at random then.
    def metadata(made):
        return {n: d for n, d in made.items() if n.startswith('lib') and n.endswith('.rmeta')}
    plain, local = metadata(plain), metadata(local)
    assert remote_messages == messages and local == plain and plain, (remote_messages, local, plain, reasons(rows))
    assert 'plain' in crates(rows, 'library_hit'), reasons(rows)
    _, rows, _ = edited(9, remote=False, **flags)
    assert 'plain' in crates(rows, 'state_loaded'), reasons(rows)

    # State saves time and decides nothing: with good, damaged and misleading state a worker makes what
    # plain Cargo makes, and the state that it leaves is good again.
    def alike(**more):
        code, messages, made, rows = ws.build(incremental=True, only=('-p', 'plain'), **more)
        assert code == 0, messages
        return messages, metadata(made), rows
    ws.write('plain/src/lib.rs', FILES['plain/src/lib.rs'] + f'pub mod still {{ pub fn says() -> &\'static str {{ "{STILL.decode()}" }} }}\n')
    ways = [None]
    ways += [w for _ in kept_in for w in (lambda *_: b'damaged', None, garbled, None, misleading, None)]
    ws.write('plain/src/part.rs', f'pub const X: i32 = 10; // {uuid.uuid4()}\n{slow}')
    time.sleep(2.1)
    alike(remote=True)
    for x, how in enumerate(ways, 11):
        if how:
            assert damage(kept_in[0], how)
        ws.write('plain/src/part.rs', f'pub const X: i32 = {x}; // {uuid.uuid4()}\n{slow}fn unused() {{}}\n')
        time.sleep(2.1)
        *plain, _ = alike()
        *remote, rows = alike(remote=True)
        assert remote == plain, (x, remote, plain)
        code = b''.join(f.read_bytes() for f in (ws.root / 'target').rglob('libplain-*.rlib'))
        assert STILL in code and STILL[::-1] not in code, (x, how)
        there = [r for r in rows if r['phase'] == 'library_remote']
        assert len(there) == 1 and (2 * there[0]['command_ms'] < cold) == (not how), (x, cold, there, reasons(rows))
        *local, rows = alike(remote=False)
        assert local == plain and 'plain' in crates(rows, 'library_hit'), (x, reasons(rows))

    # So it is if a compile over state takes too long there or is killed, and for the edit after that.
    long = SLOW.replace('300_000', '2_000_000')
    for x, how in enumerate(('too long', None, 'killed', None), 30):
        ws.write('plain/src/part.rs', f'pub const X: i32 = {x}; // {uuid.uuid4()}\n{slow}fn unused() {{}}\n' + (long % ('MORE', x) if how else ''))
        time.sleep(2.1)
        *plain, _ = alike()
        with Killer(b'rustc', b'plain', b'lib') as killer:
            if how != 'killed':
                killer.over.set()
            *remote, rows = alike(remote=True, **({'KIRI_REMOTE_TIMEOUT': '1'} if how == 'too long' else {}))
        assert remote == plain and killer.killed == (how == 'killed'), (x, remote, plain, killer.killed, reasons(rows))
        there = [bool(r['state']) for r in rows if r['phase'] == 'library_remote']
        assert there == {'too long': [], 'killed': [False], None: [True]}[how], (x, there, reasons(rows))
        assert ('plain' in crates(rows, 'library_remote_declined')) == (how == 'too long'), reasons(rows)

    # A large program stays in the pieces in which a worker left it, and is not sent again. If they are damaged or lost,
    # it is built again, and then stored whole.
    at, build = project('pieces', {'user': ()})
    (at / 'user/src').mkdir()

    def renew():
        # The same contents would have the same pieces, and one of those can be damaged.
        (at / 'user/src/data').write_bytes(os.urandom(40 << 20))
        ws.write('../pieces/user/src/main.rs', 'static DATA: &[u8] = include_bytes!("data");\n'
                 f'fn main() {{ println!("{{}}", DATA[std::env::args().count()..].len()); }} // {uuid.uuid4()}\n#[used]\nstatic NEW: [u8; 36] = *b"{uuid.uuid4()}";\n')
    for how in ('piece damaged', 'piece lost', 'list damaged') if kept_in else ():
        renew()
        said, rows = build(True)
        assert crates(rows, 'library_remote') == {'user'}, reasons(rows)
        program = (ws.root / 'target/debug/user').read_bytes()
        kept = {f: f.read_bytes() for f in filter(Path.is_file, Path(kept_in[0], 'with').rglob('*'))}
        digest = hashlib.sha256(program).hexdigest()
        assert not [f for f in kept if digest in f.name], how
        parts = [program[n:n + (32 << 20)] for n in range(0, len(program), 32 << 20)]
        def is_piece(data):
            return len(data) > 1 << 20 and data.startswith(b'\x28\xb5\x2f\xfd') and subprocess.run(['zstd', '-dcq'], input=data, stdout=subprocess.PIPE, check=True).stdout in parts
        pieces = [f for f, data in kept.items() if is_piece(data)]
        names = [re.search('[0-9a-f]{64}', f.name)[0].encode() for f in pieces]
        lists = [f for f, data in kept.items() if data.startswith(b'{') and all(n in data for n in names)]
        assert pieces and lists, (how, pieces, lists)
        def another(hit, **more):
            got, rows = build(False, **{'XDG_CACHE_HOME': str(ws.top / uuid.uuid4().hex), **more})
            there = crates(rows, 'library_hit') == {'user'}
            assert got == said and there == hit, (how, hit, got, said, reasons(rows))
            assert (ws.root / 'target/debug/user').read_bytes() == program, how
            return [(r['early_bytes'], r['early_unused']) for r in rows if r['phase'] == 'session']
        # This machine keeps them one after the other, without packing anything again, and needs no service for it.
        order = sorted({f.name.split('-')[0]: f for f in pieces}.values(), key=lambda f: parts.index(
            subprocess.run(['zstd', '-dcq', f], stdout=subprocess.PIPE, check=True).stdout))
        (mine,) = (ws.top / '.cache/kiri').rglob(f'{digest}-{len(program)}.zst')
        assert len(order) == len(parts) and mine.read_bytes() == b''.join(kept[f] for f in order), how
        another(True, XDG_CACHE_HOME=str(ws.top / '.cache'), url='grpc://127.0.0.1:1')
        another(True)
        # The hint names the pieces, so the next build fetches them before the program is asked for.
        another(True, kiri=worker.with_name('kiri'))
        early = another(True, kiri=worker.with_name('kiri'))
        size = sum({f.name.split('-')[0]: len(kept[f]) for f in pieces}.values())
        assert len(early) == 1 and early[0][0] >= size and not early[0][1], (early, size)
        # Another request has no hint. On a machine that has the program already nobody asks the service for it.
        here, other = str(ws.top / uuid.uuid4().hex), {'kiri': worker.with_name('kiri'), 'CARGO_BUILD_JOBS': '7'}
        another(True, XDG_CACHE_HOME=here)
        another(True, XDG_CACHE_HOME=here, **other)
        early = another(True, **other)
        assert len(early) == 1 and early[0][0] >= size and not early[0][1], (early, size)
        for f in lists if how == 'list damaged' else [p for p in pieces if names[0].decode() in p.name]:
            f.chmod(0o600)
            f.unlink() if how == 'piece lost' else f.write_bytes(b'damaged')
        for hit in False, True:
            another(hit)

    # If to make it is quicker than to wait for the pieces, the service has it all the same, and nothing is sent.
    if kept_in:
        session = {'kiri': worker.with_name('kiri'), 'CARGO_BUILD_JOBS': '5'}
        for remote in (False, True):
            renew()
            _, rows = build(remote, **session)
            assert crates(rows, 'library_remote') == ({'user'} if remote else set()), reasons(rows)

        def large():
            every = Path(kept_in[0], 'with').rglob('*')
            return {re.search('[0-9a-f]{64}-[0-9]+', f.name)[0] for f in every if f.is_file() and f.stat().st_size > 4 << 20}
        before = large()
        with Relay(url, speed=8 << 20) as relay:
            said, rows = build(False, url=relay.url, XDG_CACHE_HOME=str(ws.top / uuid.uuid4().hex), **session)
        assert crates(rows, 'library_skipped') == {'user'}, reasons(rows)
        assert before and large() == before, (large() ^ before, reasons(rows))
        early = []
        for _ in range(2):
            got, rows = build(False, XDG_CACHE_HOME=str(ws.top / uuid.uuid4().hex), **session)
            assert got == said and crates(rows, 'library_hit') == {'user'}, reasons(rows)
            early += [r['early_bytes'] for r in rows if r['phase'] == 'session']
        assert len(early) == 2 and min(early) > 40 << 20, early

    # State that makes rustc crash is replaced, so also an edit that is nearest to it goes on from another one. Here a
    # macro crashes if the state has code of the first version.
    at, build = project('crashes', {'mac': (), 'user': ('mac',)})
    ws.write('../crashes/mac/src/lib.rs', """use std::{env, fs, path::Path};
fn has(dir: &Path) -> bool {
    fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).any(|p| match p.is_dir() {
        true => has(&p),
        false => fs::read(&p).is_ok_and(|b| b.windows(MARK.len()).any(|w| w == MARK)),
    })
}
const MARK: &[u8] = b"made from the first version";
#[proc_macro]
pub fn crash(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let dir = env::args().find_map(|a| a.strip_prefix("incremental=").map(str::to_owned));
    if dir.is_some_and(|d| has(Path::new(&d))) {
        std::process::abort();
    }
    Default::default()
}
""")
    ws.write('../crashes/user/src/main.rs', 'mac::crash!();\nmod part;\nmod other;\nfn main() { println!("{} {} {}", part::X, other::X, part::MARK); }\n')
    for part, other in (1, 1), (2, 1), (1, 2):
        mark = 'made from the first version' if part == 1 else 'made from the second'
        ws.write('../crashes/user/src/part.rs', f'pub const X: i32 = {part};\npub static MARK: &str = "{mark}";\n{slow}')
        ws.write('../crashes/user/src/other.rs', f'pub const X: i32 = {other}; // {uuid.uuid4()}\n')
        said, rows = build(True, incremental=True)
        there = [bool(r['state']) for r in rows if r['phase'] == 'library_remote' and r['crate'] == 'user']
        assert said == f'{part} {other} {mark}\n' and there == [other == 2], (part, other, there, reasons(rows))

    # A compiler that is replaced during the build gets no state of the old one there, and leaves none.
    own = ws.top / 'toolchain'
    for d in ('bin', 'lib'):
        shutil.copytree(sdk.parent / d, own / d, symlinks=True)
    part = own / 'lib/part'
    part.write_text('one')
    ws.write('../replaces/Cargo.toml', '[package]\nname = "replaces"\nversion = "0.1.0"\nedition = "2021"\n[workspace]\n')
    ws.write('../replaces/build.rs', 'fn main() {\n    println!("cargo::rerun-if-changed=replace");\n'
             f'    if std::path::Path::new("replace").exists() {{ std::fs::write({json.dumps(str(part))}, "two").unwrap(); }}\n}}\n')
    ws.write('../replaces/Cargo.lock', 'version = 3\n\n[[package]]\nname = "replaces"\nversion = "0.1.0"\n')
    for x, replace in enumerate((False, False, True)):
        ws.write('../replaces/src/lib.rs', f'pub const X: i32 = {x}; // {uuid.uuid4()}\n{slow}')
        if replace:
            ws.write('../replaces/replace', '')
        time.sleep(2.1)
        code, messages, _, rows = ws.build(remote=True, incremental=True, only=('--manifest-path', '../replaces/Cargo.toml'),
                                           RUSTC=str(own / 'bin/rustc'), CARGO_TARGET_DIR=str(ws.root / 'target'))
        assert code == 0, messages
        there = [bool(r['state']) for r in rows if r.get('crate') == 'replaces' and r['phase'] == 'library_remote']
        assert there == [x == 1], (x, there, reasons(rows))
        assert ('replaces' in crates(rows, 'state_stored')) == (not replace), (x, rows)
        assert (('replaces', 'the compiler changed') in reasons(rows)) == replace, reasons(rows)
    shutil.rmtree(own)

    # What a library can load is known from its command, and all that rustc says must be in it.
    def crate(name, src, deps=(), more='', main='lib', version='0.1.0', at=None):
        deps = ''.join(f'{n} = {{ path = "../{d}", package = "{p}" }}\n' for n, d, p in deps)
        ws.write(f'../loads/{at or name}/Cargo.toml', f'[package]\nname = "{name}"\nversion = "{version}"\nedition = "2021"\n'
                 f'{more}[dependencies]\n{deps}')
        ws.write(f'../loads/{at or name}/src/{main}.rs', f'{src}\n// {uuid.uuid4()}\n')

    def macro(name, text):
        return (f'use proc_macro::TokenStream;\n#[proc_macro] pub fn {name}(_: TokenStream) -> TokenStream '
                f'{{ {text}.parse().unwrap() }}')

    def top(name='top'):
        crate(name, 'fn main() { println!("{}", mid::mid() + over::over()); }', same('mid', 'over'), main='main', at='top')
        time.sleep(2.1)

    def same(*names):
        return [(n, n, n) for n in names]
    below = ['two1', 'two2', 'deepest', 'bare', 'below', 'unused', 'text', 'seven', 'idle', 'dynamic', 'again', 'mid', 'over']
    ws.write('../loads/Cargo.toml', f'[workspace]\nresolver = "2"\nmembers = ["top"]\nexclude = {json.dumps(below)}\n')
    crate('two', 'pub struct T;\npub fn two() -> i32 { 1 }', version='1.0.0', at='two1')
    crate('two', 'pub fn two() -> i32 { 2 }', version='2.0.0', at='two2')
    crate('deepest', '#![no_std]\npub fn zero() -> i32 { 0 }')
    crate('bare', '#![no_std]\npub fn bare() -> i32 { deepest::zero() }', same('deepest'))
    crate('below', 'pub fn below() -> i32 { 3 }')
    crate('unused', 'pub fn unused() -> i32 { below::below() }', same('below'))
    crate('text', 'pub fn text() -> String { "7".into() }')
    crate('seven', macro('seven', 'text::text()'), same('text'), '[lib]\nproc-macro = true\n')
    crate('idle', macro('idle', '"8"'), more='[lib]\nproc-macro = true\n')
    crate('dynamic', 'pub fn dynamic() -> i32 { below::below() }', same('below'), '[lib]\ncrate-type = ["dylib", "rlib"]\n')
    crate('again', 'pub use seven::seven;\npub use two::T;\n#[macro_export] macro_rules! again { () => { $crate::seven!() } }',
          [*same('seven', 'idle'), ('two', 'two1', 'two')])
    crate('mid', 'pub use bare;\npub fn mid() -> i32 { other::two() + two::two() + bare::bare() + again::again!() }',
          [*same('bare', 'unused', 'again'), ('other', 'two1', 'two'), ('two', 'two2', 'two')])
    crate('over', 'pub fn over() -> i32 { dynamic::dynamic() }', same('dynamic'))
    top()
    loads = dict(only=('--manifest-path', '../loads/Cargo.toml'), CARGO_TARGET_DIR=str(ws.root / 'target'))
    code, messages, _, rows = ws.build(remote=True, **loads)
    assert code == 0, (messages, reasons(rows))
    assert output(ws, 'top') == '13\n', output(ws, 'top')

    def noted(library):
        """Where Kiri remembers what this library can load."""
        contents = library.read_bytes()
        contents = {'hash': hashlib.sha256(contents).hexdigest(), 'size': len(contents)}
        key = json.dumps(['loads/1', contents], separators=(',', ':'))
        return ws.top / '.cache/kiri/digests' / hashlib.sha256(key.encode()).hexdigest()

    def made(name='lib'):
        """Without the file that `meddle` writes."""
        made = (p for p in (ws.root / 'target').rglob(f'{name}*') if p.suffix in ('.rlib', '.rmeta', '.so'))
        return sorted(p for p in made if 'incremental' not in p.parts and not p.name.startswith('libother-'))
    more = {}
    for p in made():
        said = subprocess.run([sdk / 'rustc', '-Zls=root', p], env={'RUSTC_BOOTSTRAP': '1', 'PATH': '/usr/bin:/bin'},
                              capture_output=True, text=True, check=True).stdout
        about, names = said.split('=External Dependencies=\n')
        names = {f'lib{l.split()[1]}' for l in names.splitlines() if l.strip()}
        names = {n for n in names if not list(sdk.parent.glob(f'lib/rustlib/*/lib/{n}.*'))}
        known = set(json.loads(noted(p).read_text()))
        # What a macro was made from does not reach the crates that use it.
        assert 'proc_macro true' in about and not known or names <= known, (p.name, names - known)
        more[p.stem.rsplit('-', 1)[0]] = len(known - names)
    assert set(more) == {f'lib{n}' for n in ('two', *below[2:])} and more['libmid'] >= 1, more
    # Without such a list rustc is asked. One that is too short costs a try there, and no more.
    for short in (False, True):
        for p in made('libmid-'):
            noted(p).write_text('[]') if short else noted(p).unlink()
        top()
        code, messages, _, rows = ws.build(remote=True, kept=True, **loads)
        assert code == 0 and not messages and output(ws, 'top') == '13\n', (short, messages, reasons(rows))
        home = [r['reason'] for r in rows if r['phase'] == 'library_remote_declined']
        if short:
            assert len(home) == 1 and home[0].startswith('it failed there'), home
        else:
            assert crates(rows, 'library_remote') == {'top'}, (home, rows)
    # From then on rustc is asked about that library, also after it was restored.
    for kept in (True, False):
        top(f'peak{int(kept)}')
        code, messages, _, rows = ws.build(remote=True, kept=kept, **loads)
        assert code == 0 and not messages, (messages, reasons(rows))
        assert crates(rows, 'library_remote') == {f'peak{int(kept)}'}, (kept, reasons(rows))
        assert [json.loads(noted(p).read_text()) for p in made('libmid-') if p.suffix == '.rlib'] == [None], kept

    # Nobody waits twice for a service without workers, or for one that goes silent.
    def alone(what, at, **more):
        for name in ('traces/src/lib.rs', 'relays/src/lib.rs', 'sleeps/src/lib.rs'):
            ws.write(name, FILES[name] + f'// {uuid.uuid4()}\n')
        time.sleep(2.1)
        code, messages, _, rows = ws.build(remote=True, only=('-p', 'sleeps'), url=at, **more)
        assert code == 0, messages
        said = [r for r in reasons(rows) if 'no answer' in r[1]]
        line = told(messages)
        waits.append(f'{what} {ws.took:.0f} s')
        return ws.took, said, line

    waits = []
    for at in idle:
        took, said, line = alone('no workers', at)
        assert 60 < took < 100 and said and len(line) == 1 and 'the service has no workers' in line[0], (took, said, line)
    with Relay(url) as relay:
        took, said, line = alone('silence', relay.url, KIRI_REMOTE_TIMEOUT='20')
        assert relay.silent and took < 140 and said and len(line) == 1, (relay.silent, took, said, line)

    # A busy service is no dead one: who waited too long comes home alone.
    for at in single:
        # What a command had of its worker, in milliseconds.
        def had(rows):
            return {r['crate']: [r[f'{k}_ms'] for k in ('wait', 'inputs', 'command', 'outputs')]
                    for r in rows if r['phase'] == 'library_remote'}
        # Its first command brings the toolchain there. If that were `before`, `long` would wait for it too.
        code, messages, _, rows = ws.build(remote=True, only=ws.renewed(['before']), url=at, KIRI_REMOTE_PLATFORM='kind=single')
        assert code == 0 and crates(rows, 'library_remote') == {'before'}, (messages, reasons(rows))
        first = sum(had(rows)['before'][1:]) / 1000
        names = ['long', 'before', *MANY, 'after', 'later']
        only = ws.renewed(names)
        code, messages, plain, _ = ws.build(only=only)
        assert code == 0, messages
        code, remote_messages, remote, rows = ws.build(remote=True, only=only, url=at, KIRI_REMOTE_QUEUE='5',
                                                     KIRI_REMOTE_PLATFORM='kind=single')
        assert code == 0 and remote_messages == messages and remote == plain, (remote_messages, reasons(rows))
        home = {r['crate']: r['reason'] for r in rows if r.get('phase') == 'library_remote_declined'}
        assert home and set(home.values()) == {'every worker was busy for 5 s'}, home
        there = crates(rows, 'library_remote')
        assert there | set(home) == set(names) and {'long', 'later'} <= there, (ws.took, first, had(rows), reasons(rows))
        waits.append(f'busy {ws.took:.0f} s, {len(home)} of {len(names)} came home, the first command there took {first:.1f} s')

    # `kiri` keeps more workers at work than this machine has processors.
    for folder in kept_in:
        only = ws.renewed(['before', *MANY])[2:]
        for name in MANY:
            ws.write(f'{name}/src/lib.rs', f'{slow}// {uuid.uuid4()}\n')
        time.sleep(2.1)
        most, ended = 0, threading.Event()

        def watch():
            global most
            while not ended.wait(0.05):
                most = max(most, len(os.listdir(Path(folder, 'with/actions'))))
        watcher, processors = threading.Thread(target=watch), os.sched_getaffinity(0)
        watcher.start()
        os.sched_setaffinity(0, {min(processors)})
        try:
            code, messages, _, rows = ws.build(remote=True, only=only, kiri=worker.with_name('kiri'))
        finally:
            os.sched_setaffinity(0, processors)
            ended.set()
            watcher.join()
        assert code == 0 and set(MANY) <= crates(rows, 'library_remote'), (messages, reasons(rows))
        assert most >= 3, f'{most} at once for one processor'
        waits.append(f'{most} at once for one processor')
        # What workers made is in the hint for the next build, on another machine too.
        code, messages, _, rows = ws.build(remote=True, only=only, kiri=worker.with_name('kiri'), XDG_CACHE_HOME=str(ws.top / 'other'))
        assert code == 0 and crates(rows, 'library_hit') >= set(MANY), (messages, reasons(rows))
        ran = crates(rows, 'library_remote') | crates(rows, 'library_published')
        assert not ran, (ran, reasons(rows))
        early = [r['early_bytes'] for r in rows if r['phase'] == 'session']
        assert len(early) == 1 and early[0] > 0, early

    # The service chooses workers by the property, the key does not have it.
    several = ['before', *MANY]
    for at in single:
        for platform, line in (
                ('kind=single', None),
                ('kind=other', 'the service has no workers'),
                ('kind', 'KIRI_REMOTE_PLATFORM needs name=value, and has `kind`')):
            only = ws.renewed(several)
            code, messages, plain, _ = ws.build(only=only)
            assert code == 0, messages
            code, remote_messages, remote, rows = ws.build(
                remote=True, only=only, url=at, KIRI_REMOTE_QUEUE='30' if line is None else '5',
                KIRI_REMOTE_PLATFORM=platform)
            assert code == 0 and remote == plain, (remote_messages, reasons(rows))
            assert crates(rows, 'library_remote') == (set() if line else set(several)), reasons(rows)
            said = told(remote_messages)
            assert len(said) == bool(line) and (not line or line in said[0]), said
            assert [l for l in remote_messages if l not in said] == messages, remote_messages
            code, messages, local, rows = ws.build(remote=False, only=only, url=at)
            assert code == 0 and local == plain and crates(rows, 'library_hit') == set(several), reasons(rows)

    # Workers of another architecture get only what is under way when that is found out.
    for at in foreign:
        only = ws.renewed(several)
        code, messages, _, rows = ws.build(remote=True, only=('-j', '2', *only[2:]), url=at)
        assert code == 0, messages
        assert len(told(messages)) == 1 and 'cannot start programs of this machine' in told(messages)[0], (told(messages), reasons(rows))
        sent = crates(rows, 'library_remote_declined')
        assert 0 < len(sent) <= 2 and not crates(rows, 'library_remote'), reasons(rows)
        waits.append(f'{len(sent)} of {len(several)} sent to a wrong worker')
        # Once the service has a right one, it is used.
        once = Path(kept_in[0], 'foreign.once')
        once.with_suffix('.actions').unlink()
        once.touch()
        code, messages, _, rows = ws.build(remote=True, only=ws.renewed(['long', 'after']), url=at)
        once.unlink()
        assert code == 0 and crates(rows, 'library_remote_declined') == {'long'}, (messages, reasons(rows))
        assert crates(rows, 'library_remote') == {'after'}, reasons(rows)

print(f'remote runs: {len(expected)} compiles run remotely and restored locally, '
      f'bytes equal plain Cargo; {len(ASKS) - len(HERE)} of {len(ASKS)} macros too; {waits}')
