"""A whole request that is restored before Cargo looks into its target folder, on Linux or macOS with a C compiler:

    python3 -I whole_request.py KIRI SDK_BIN

Builds a small project with `kiri` in an empty target folder, again and again. What nothing has
changed must come back at once, and Cargo must find all of it fresh. After each edit the program
must say what plain Cargo's says, whatever is stored.
"""
import contextlib
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from machine import TEMPORARY, side_by_side

kiri, sdk = (Path(a).resolve(strict=True) for a in sys.argv[1:3])
top = Path(tempfile.mkdtemp(prefix='whole-request.', dir=TEMPORARY)).resolve()


def write(p, text):
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(text)


MACRO = '''use proc_macro::TokenStream;
#[proc_macro] pub fn notes(_: TokenStream)->TokenStream {
    let dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("notes");
    let mut all: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap()).collect();
    all.sort();
    format!("{:?}", all.concat()).parse().unwrap()
}
'''
DECLARES = '''fn main() {
    println!("cargo:rerun-if-changed=input.txt");
    println!("cargo:rerun-if-env-changed=CHOSEN");
    let made = format!("pub const MADE: &str = {:?};", (std::fs::read_to_string("input.txt").unwrap(), std::env::var("CHOSEN")));
    std::fs::write(std::env::var("OUT_DIR").unwrap() + "/made.rs", made.replace("= (", "= stringify!((").replace(");", "));")).unwrap();
}
'''
# Cargo runs it again after any change to its package.
SILENT = '''fn main() {
    let mut all: Vec<_> = std::fs::read_dir("data").unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    all.sort();
    println!("cargo:rustc-env=DATA={}", all.join("+"));
}
'''
MAIN = '''mod part;
fn main() {
    println!("{} {} {}", low::MADE, low::NAME, part::PART);
    println!("{} {:?} {:?}", silent::DATA, option_env!("SEEN"), option_env!("SET"));
    println!("{} {}", macros::notes!(), cfg!(feature = "more"));
    println!("{} {}", cfg!(debug_assertions), cfg!(chosen));
}
#[test] fn runs() {
    use std::io::Write;
    writeln!(std::fs::File::options().append(true).create(true).open(env!("CARGO_MANIFEST_DIR").to_owned() + "/../ran").unwrap(), "ran").unwrap();
    assert!(part::PART < 100);
}
'''


class Project:
    def __init__(self, name):
        self.dir = top / name / 'project'
        self.target = self.dir / 'target'
        self.log = top / name / 'events'
        d = self.dir
        write(d / 'Cargo.toml', '[workspace]\nresolver="2"\nmembers=["app","low","macros","silent","other"]\n[workspace.lints.rust]\nunexpected_cfgs="allow"\n')
        head = '[package]\nname="{}"\nversion="1.0.0"\nedition="2021"\n'
        write(d / 'app/Cargo.toml', head.format('app') + '[features]\nmore=[]\n[lints]\nworkspace=true\n[dependencies]\n' + ''.join(f'{n}={{path="../{n}"}}\n' for n in ('low', 'macros', 'silent')))
        write(d / 'app/src/main.rs', MAIN)
        write(d / 'app/src/part.rs', 'pub const PART: u32 = 1;\n')
        write(d / 'app/notes/one', 'one')
        write(d / 'low/Cargo.toml', head.format('low') + 'description="first"\n')
        write(d / 'low/build.rs', DECLARES)
        write(d / 'low/input.txt', 'input')
        write(d / 'low/src/lib.rs', 'include!(concat!(env!("OUT_DIR"), "/made.rs"));\npub const NAME: &str = env!("CARGO_PKG_DESCRIPTION");\nfn unused() {}\n')
        write(d / 'macros/Cargo.toml', head.format('macros') + '[lib]\nproc-macro=true\n')
        write(d / 'macros/src/lib.rs', MACRO)
        write(d / 'silent/Cargo.toml', head.format('silent'))
        write(d / 'silent/build.rs', SILENT)
        write(d / 'silent/data/a', '')
        write(d / 'silent/src/lib.rs', 'pub const DATA: &str = env!("DATA");\n')
        write(d / 'other/Cargo.toml', head.format('other'))
        write(d / 'other/src/lib.rs', '')
        home = top / name / 'home'
        home.mkdir()
        self.env = dict(PATH=f'{sdk}:/usr/bin:/bin', HOME=str(home), CARGO_HOME=str(home / 'cargo'), LC_ALL='C',
                        TMPDIR=str(top / name), KIRI_NATIVE_METRICS=str(self.log), CARGO_NET_OFFLINE='true')
        subprocess.run([sdk / 'cargo', 'generate-lockfile'], cwd=d, env=self.env, check=True, capture_output=True)
        self.settle()

    def settle(self):
        """Nothing was written just before the next build."""
        time.sleep(.1)

    def start(self, *args, program=kiri, **env):
        return subprocess.Popen([program, *args], cwd=self.dir, env=self.env | env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def run(self, *args, ok=True, **more):
        child = self.start(*args, **more)
        out, err = child.communicate()
        assert (child.returncode == 0) == ok, (args, child.returncode, out, err)
        return out, err

    def events(self):
        return [json.loads(line) for line in self.log.read_text().splitlines()] if self.log.exists() else []

    def empty(self):
        shutil.rmtree(self.target, ignore_errors=True)

    def build(self, *args, **env):
        """In an empty folder. Returns what happened to the whole, how many commands ran or were restored alone, and what Cargo said."""
        self.empty()
        self.log.unlink(missing_ok=True)
        args = args or ('build',)
        said = self.run(*args, **env)
        self.run('finish')
        phases = [e['phase'] for e in self.events()]
        whole = [p for p in phases if p.startswith('whole_')]
        single = [p for p in phases if p.split('_', 1)[-1] in ('hit', 'local', 'published') and not p.startswith('whole_')]
        return whole, len(single), said

    def program(self, *args, **env):
        return self.run(program=self.target / 'debug/app', *args, **env)[0]

    def plain(self, *args, **env):
        """The program that Cargo alone makes, in a folder of its own."""
        target = self.dir.parent / 'plain'
        shutil.rmtree(target, ignore_errors=True)
        self.run(*(args or ('build',)), program=sdk / 'cargo', CARGO_TARGET_DIR=str(target), **env)
        return self.run(program=target / 'debug/app')[0]

    def hit(self, *args, **env):
        whole, single, said = self.build(*args, **env)
        assert whole == ['whole_hit'] and not single, ('not restored at once', args, env, whole, single, self.events())
        return said

    def miss(self, *args, **env):
        whole, single, said = self.build(*args, **env)
        assert whole[0] == 'whole_miss' and single, ('restored', args, env, whole, single)
        return said

    def filled(self, *args, **env):
        whole, _, said = self.build(*args, **env)
        assert whole == ['whole_miss', 'whole_published'], (whole, [e for e in self.events() if e['phase'].startswith('whole')])
        return said


def hits():
    p = Project('hits')
    first = p.filled()
    want = p.program()
    assert want == p.plain(), want
    files = lambda t: {str(f.relative_to(t)): f for f in t.rglob('*') if f.is_file() and 'incremental' not in f.parts and not f.name.startswith('.cargo')}
    before = {n: (f.read_bytes(), f.stat().st_mode) for n, f in files(p.target).items()}
    second = p.hit()
    assert p.program() == want
    after = {n: (f.read_bytes(), f.stat().st_mode) for n, f in files(p.target).items()}
    # What Cargo asked the compiler. It writes that anew, in some order.
    assert before.pop('.rustc_info.json') and after.pop('.rustc_info.json')
    # On macOS debug information stays in the object files, and the program or library names those
    # that it needs. A result has no others when the compile was incremental.
    outputs = [body for n, (body, _) in before.items() if not n.endswith(('.o', '.d', '.rmeta'))]
    unnamed = lambda n: n.endswith('.rcgu.o') and not any(n.rsplit('/', 1)[-1].encode() + b'\0' in body for body in outputs)
    for n in [n for n in before.keys() - after.keys() if unnamed(n)]:
        del before[n]
    assert before == after, sorted(n for n in before.keys() | after.keys() if before.get(n) != after.get(n))
    # Cargo shows the warnings again, as in a folder that it finds fresh.
    warned = lambda said: [line for line in said[1].splitlines() if 'unused' in line]
    assert warned(first) and warned(first) == warned(second), (first, second)
    # Plain Cargo has the same files there, except the program behind each launcher, and finds what was restored fresh.
    out, err = p.run('build', '-v', program=sdk / 'cargo')
    assert 'Running' not in err and 'Fresh app' in err, err
    p.empty()
    p.run('build', program=sdk / 'cargo')
    # Object files have another name after every incremental compile.
    names = lambda all: {n for n in all if not n.endswith(('.program', '.rcgu.o', '.rustc_info.json'))}
    assert names(files(p.target)) == names(after), names(files(p.target)) ^ names(after)


def edits():
    p = Project('edits')
    d = p.dir
    p.filled()
    other = d.parent / 'rustc'
    write(other, f'#!/bin/sh\nexec {sdk}/rustc "$@"\n')
    other.chmod(0o755)
    replace = lambda name, a, b: lambda: write(d / name, (d / name).read_text().replace(a, b))
    more = lambda name, text: lambda: write(d / name, text)
    cases = {
        'a source': (replace('app/src/part.rs', '= 1', '= 2'), (), {}),
        'a library': (replace('low/src/lib.rs', 'env!("CARGO_PKG_DESCRIPTION")', '"edited"'), (), {}),
        'a manifest': (replace('low/Cargo.toml', 'first', 'second'), (), {}),
        'a default feature': (replace('app/Cargo.toml', 'more=[]', 'more=[]\ndefault=["more"]'), (), {}),
        'a profile': (replace('Cargo.toml', '[workspace.lints', '[profile.dev]\ndebug-assertions=false\n[workspace.lints'), (), {}),
        'a script': (replace('silent/build.rs', 'join("+")', 'join("-")+"!"'), (), {}),
        'a macro': (replace('macros/src/lib.rs', 'all.concat()', 'all.concat()+"!"'), (), {}),
        'what a script declares': (more('low/input.txt', 'changed'), (), {}),
        'a file for a silent script': (more('silent/data/b', ''), (), {}),
        'a file for a macro': (more('app/notes/two', 'two'), (), {}),
        'a setting': (more('.cargo/config.toml', '[build]\nrustflags=["--cfg=chosen"]\n'), (), {}),
        'a variable in the settings': (more('.cargo/config.toml', '[env]\nSET="set"\n'), (), {}),
        'included settings': (more('.cargo/config.toml', 'include=[{path="more.toml", optional=true}]\n'), (), {}),
        'a feature': (lambda: None, ('build', '--features', 'app/more'), {}),
        'a variable in the source': (lambda: None, (), dict(SEEN='seen')),
        'a variable of a script': (lambda: None, (), dict(CHOSEN='chosen')),
        'compiler flags': (lambda: None, (), dict(RUSTFLAGS='--cfg=chosen')),
        'a profile in a variable': (lambda: None, (), dict(CARGO_PROFILE_DEV_DEBUG_ASSERTIONS='false')),
        'another compiler': (lambda: None, (), dict(RUSTC=str(other))),
        'without incremental state': (lambda: None, (), dict(CARGO_INCREMENTAL='0')),
    }
    kept = d.parent / 'kept'
    shutil.copytree(d, kept, ignore=shutil.ignore_patterns('target'))
    for name, (edit, args, env) in cases.items():
        edit()
        p.settle()
        want = p.plain(*args, **env)
        p.miss(*args, **env)
        assert p.program() == want, (name, want)
        # The next time this is known as well.
        p.hit(*args, **env)
        assert p.program() == want, (name, 'restored', want)
        for f in [f for f in d.rglob('*') if f.is_file() and 'target' not in f.parts]:
            old = kept / f.relative_to(d)
            if not old.exists():
                f.unlink()
            elif old.read_bytes() != f.read_bytes():
                write(f, old.read_text())
        shutil.rmtree(d / '.cargo', ignore_errors=True)
        p.settle()
        # The files have new times. Cargo has the newest one in its record of a script that
        # declares nothing, so it runs that again, and what uses it.
        whole, _, _ = p.build()
        again = {e.get('crate') or e.get('package') for e in p.events() if e['phase'] in ('library_hit', 'script_hit')}
        others = [e for e in p.events() if e['phase'].endswith(('_published', '_local'))]
        assert whole == ['whole_hit'] and again <= {'silent', 'app'} and not others, (name, whole, again, others)
    # rustc refuses two files for one module.
    write(d / 'app/src/part/mod.rs', '')
    p.empty()
    _, err = p.run('build', ok=False)
    assert 'E0761' in err, err


def beside():
    """An edit between the restore and Cargo's first look, and one during a build."""
    p = Project('beside')
    source, edit, rustc = p.dir / 'app/src/part.rs', p.dir.parent / 'edit', p.dir.parent / 'rustc'
    part = lambda n: f'pub const PART: u32 = {n};\n'
    # A compiler that edits. Cargo asks it for its version twice, the second time just before it looks into the
    # target folder. That answer comes when everything is restored, but the compiler runs meanwhile.
    write(rustc, f'#!/bin/sh\n[ -e {edit} ] && . {edit}\nexec {sdk}/rustc "$@"\n')
    rustc.chmod(0o755)
    p.env['RUSTC'] = str(rustc)
    p.filled()
    write(edit, f'''if [ "$1" = -vV ] && ! mkdir {p.dir.parent}/asked 2> /dev/null; then
        n=0; until [ -d {p.target}/debug ] || [ $n = 1000 ]; do sleep .01; n=$((n+1)); done
        [ -d {p.target}/debug ] && echo "{part(7).strip()}" > {source}
    fi
    ''')
    whole, single, _ = p.build()
    assert whole == ['whole_hit'] and single == 1, (whole, single)
    assert ' 7\n' in p.program(), p.program()
    edit.unlink()
    write(source, part(1))
    p.settle()
    p.hit()
    assert ' 1\n' in p.program()
    # The same for a build that is to be stored: it fits neither the old sources nor the new ones.
    write(edit, f'case "$*" in *"--crate-name app "*) echo "{part(8).strip()}" > {source};; esac\n')
    write(source, part(3))
    p.settle()
    whole, _, _ = p.build()
    assert whole == ['whole_miss', 'whole_local'], whole
    assert ' 8\n' in p.program()
    edit.unlink()
    write(source, part(3))
    p.settle()
    p.miss()
    assert ' 3\n' in p.program()
    # Another Cargo builds a part of it in the same folder meanwhile. What is left is not the whole request.
    write(source, part(5))
    p.settle()
    write(edit, f'''if [ "$1" = -vV ] && [ -e {p.dir.parent}/other ]; then
        rm {p.dir.parent}/other; env -u RUSTC_WRAPPER {sdk}/cargo build -p macros > /dev/null 2>&1
    fi
    ''')
    (p.dir.parent / 'other').touch()
    whole, _, _ = p.build()
    assert whole == ['whole_miss', 'whole_local'] and ' 5\n' in p.program(), whole
    edit.unlink()
    p.filled()
    p.hit()
    write(source, part(3))
    p.settle()
    # After a restore an edit is compiled, and nothing else.
    p.hit()
    write(source, 'pub const PART: u32 = 4;\n')
    p.log.unlink()
    p.run('build')
    p.run('finish')
    ran = [e['crate'] for e in p.events() if e['phase'] in ('library_published', 'library_local', 'library_hit')]
    assert ran == ['app'] and ' 4\n' in p.program(), ran


def commands():
    """Tests run every time. Checks and Clippy say the same again."""
    p = Project('commands')
    ran = lambda: len((p.dir / 'ran').read_text().splitlines())
    p.filled('test')
    assert ran() == 1
    p.hit('test')
    assert ran() == 2
    write(p.dir / 'app/src/part.rs', 'pub const PART: u32 = 100;\n')
    p.settle()
    p.empty()
    p.run('test', ok=False)
    p.run('finish')
    p.empty()
    out, _ = p.run('test', ok=False)
    assert 'runs ... FAILED' in out and ran() == 4, out
    # What fails is not stored, also if it is the first command, and Kiri says so.
    for args in (('build',), ('build', '-p', 'other')):
        for part in ('app/src/part.rs', 'other/src/lib.rs'):
            write(p.dir / part, 'nothing!();\n')
        p.settle()
        p.build(*args, ok=False)
        reasons = [e['reason'] for e in p.events() if e['phase'] == 'whole_local']
        assert reasons == ['the build failed'], (args, p.events())
    write(p.dir / 'other/src/lib.rs', '')
    write(p.dir / 'app/src/part.rs', 'pub const PART: u32 = 1;\n')
    p.settle()
    for args in (('check',), ('clippy',), ('build', '-p', 'low'), ('build', '--release'), ('test', '--workspace', '--no-run'), ('check', '--all-targets')):
        # Without how many each target has: a library and its tests share them, and Cargo counts them for the first one.
        warned = lambda said: sorted(line for line in said[1].splitlines() if line.startswith('warning') and ' generated ' not in line)
        first = warned(p.filled(*args))
        again = warned(p.hit(*args))
        assert first and again == first, (args, first, again)
    assert ran() == 4
    out, _ = p.run('run')
    p.empty()
    assert p.run('run')[0] == out


def folders():
    """Another target folder or another checkout is another place."""
    p = Project('folders')
    p.filled()
    want = p.program()
    elsewhere = p.dir.parent / 'elsewhere'
    for _ in range(2):
        shutil.rmtree(elsewhere, ignore_errors=True)
        p.run('build', '--target-dir', str(elsewhere))
        p.run('finish')
        assert p.run(program=elsewhere / 'debug/app')[0] == want
    whole = [e['phase'] for e in p.events() if e['phase'].startswith('whole_')]
    assert whole[-1] == 'whole_hit', whole
    copy = p.dir.parent / 'copy'
    shutil.copytree(p.dir, copy, ignore=shutil.ignore_patterns('target'))
    write(copy / 'app/src/part.rs', 'pub const PART: u32 = 5;\n')
    p.settle()
    first, p.dir, p.target = p.dir, copy, copy / 'target'
    p.miss()
    assert ' 5\n' in p.program()
    p.hit()
    assert ' 5\n' in p.program()
    p.dir, p.target = first, first / 'target'
    p.hit()
    assert p.program() == want
    # Below the workspace Cargo builds in the same folder.
    p.dir = first / 'app'
    p.filled()
    p.hit()
    assert p.program() == want
    p.dir = first
    # Machines with different C tools share a store. Each gets its own results back.
    tool = p.dir.parent / 'tools/cc'
    p.env['PATH'] = f'{tool.parent}:{p.env["PATH"]}'

    def machine(n):
        write(tool, f'#!/bin/sh\n# {n}\nexec /usr/bin/cc "$@"\n')
        tool.chmod(0o755)
        p.settle()
    for n in (1, 2):
        machine(n)
        p.filled()
        assert p.program() == want
    for n in (1, 2, 1):
        machine(n)
        p.hit()
        assert p.program() == want


def compare(p, change, *args, target=lambda n: None, stored=True, cargo=sdk / 'cargo', **env):
    """Each build says the same as Cargo's own, also when it fails."""
    wholes = []
    for n in (1, 1, 2, 1):
        change(n)
        p.settle()
        shown = {}
        for program in (kiri, cargo):
            p.empty()
            target(n)
            p.log.unlink(missing_ok=True)
            child = p.start(*args, program=program, **env)
            _, err = child.communicate()
            built = (p.target / 'debug/app').exists()
            shown[program] = (child.returncode, p.program() if built else [line for line in err.splitlines() if line.startswith('error')])
            if program == kiri:
                p.run('finish')
                wholes.append([e['phase'] for e in p.events() if e['phase'].startswith('whole_')])
        assert shown[kiri] == shown[cargo], (args, n, shown, wholes)
    assert (['whole_hit'] in wholes) == stored, wholes


def values():
    """What a command reads decides with the values that this command had, not with the user's."""
    # `cargo run` becomes the program that it runs. The Cargo that this starts, or becomes, is not the user's.
    # On macOS Kiri does not see what a script asks for and does not declare, with one command either.
    said = 'rerun-if-changed=build.rs' if sys.platform == 'linux' else 'rerun-if-env-changed=GIVEN'
    for how in ('spawn', 'exec'):
        p = Project(f'values-{how}')
        write(p.dir / 'silent/build.rs', 'fn main() { println!("cargo:SAID"); println!("cargo:rustc-env=DATA={}", std::env::var("GIVEN").unwrap_or_default()); }'.replace('SAID', said))
        write(p.dir / 'other/src/main.rs', '''fn main() {
            use std::os::unix::process::CommandExt;
            let mut cargo = std::process::Command::new(std::env::var("CARGO").unwrap());
            cargo.args(["build", "-p", "app"]).env("GIVEN", std::fs::read_to_string("given").unwrap());
            if std::env::args().nth(1).unwrap() == "exec" { panic!("{}", cargo.exec()); }
            assert!(cargo.status().unwrap().success());
        }''')
        # Only a part of the folder is known: that of the program itself.
        compare(p, lambda n: write(p.dir / 'given', f'given {n}'), 'run', '-p', 'other', '--', how, stored=False)
    # A script that becomes the Cargo of this request, as another subcommand or in its place, and tells it something else.
    for name, line, args in (('cargo-ship', 'export GIVEN=$(cat given); exec cargo build', ['ship']),
                             ('cargo', f'export GIVEN=$(cat given); exec {sdk}/cargo "$@"', ['build']),
                             ('cargo-ship', 'exec cargo build --config "env.GIVEN=\'$(cat given)\'"', ['ship'])):
        p = Project(f'values-{name}-{len(line)}')
        write(p.dir / 'silent/build.rs', 'fn main() { println!("cargo:SAID"); println!("cargo:rustc-env=DATA={}", std::env::var("GIVEN").unwrap_or_default()); }'.replace('SAID', said))
        tool = p.dir.parent / 'tools' / name
        write(tool, f'#!/bin/sh\n{line}\n')
        tool.chmod(0o755)
        p.env['PATH'] = f'{tool.parent}:{p.env["PATH"]}'
        compare(p, lambda n: write(p.dir / 'given', f'given-{n}'), *args, stored=False, cargo=tool if name == 'cargo' else sdk / 'cargo')
    # In another folder it has nothing to do with this request.
    p = Project('values-elsewhere')
    write(p.dir / 'other/src/main.rs', 'fn main() { assert!(std::process::Command::new(std::env::var("CARGO").unwrap()).args(["build", "-p", "app", "--target-dir", "../elsewhere"]).status().unwrap().success()); }')
    p.filled('run', '-p', 'other')
    # A tool that only Cargo's settings name.
    p = Project('values-tool')
    tool = p.dir.parent / 'tools/mine'
    write(p.dir / '.cargo/config.toml', f'[env]\nCC="{tool}"\n')
    write(p.dir / 'silent/build.rs', 'fn main() { println!("cargo:rerun-if-env-changed=CC"); let o = std::process::Command::new(std::env::var("CC").unwrap()).output().unwrap(); println!("cargo:rustc-env=DATA={}", String::from_utf8(o.stdout).unwrap().trim()); }')

    def tool_says(n):
        write(tool, f'#!/bin/sh\necho {n}\n')
        tool.chmod(0o755)
    compare(p, tool_says, 'build')
    # One that is found from the folder of the package.
    p = Project('values-relative')
    tool = p.dir / 'silent/tools/cmake'
    write(p.dir / 'silent/build.rs', 'fn main() { println!("cargo:rerun-if-changed=build.rs"); let o = std::process::Command::new("cmake").output().unwrap(); println!("cargo:rustc-env=DATA={}", String::from_utf8(o.stdout).unwrap().trim()); }')
    p.env['PATH'] = f'{sdk}:tools:/usr/bin:/bin'
    compare(p, tool_says, 'build')
    # Another folder with settings for Clippy.
    p = Project('values-clippy')
    write(p.dir / 'app/src/main.rs', 'fn many(_: u8, _: u8, _: u8) {}\nfn main() { many(1, 2, 3) }\n')
    said = []
    for n in (9, 9, 1):
        write(p.dir.parent / f'most-{n}/clippy.toml', f'too-many-arguments-threshold={n}\n')
        p.settle()
        p.empty()
        said.append('too many arguments' in p.run('clippy', CLIPPY_CONF_DIR=str(p.dir.parent / f'most-{n}'))[1])
        p.run('finish')
    assert said == [False, False, True], said
    # The user's own files in the target folder.
    p = Project('values-target')
    write(p.dir / 'silent/build.rs', 'fn main() { println!("cargo:rerun-if-changed=TARGET/declared"); println!("cargo:rustc-env=DATA={}", std::fs::read_to_string("TARGET/declared").unwrap()); }'.replace('TARGET', str(p.target)))

    def own(n):
        write(p.target / 'declared', str(n))
        write(p.target / 'included', str(n))
    compare(p, lambda n: None, 'build', target=own, stored=False)
    write(p.dir / 'silent/build.rs', SILENT)
    write(p.dir / 'silent/src/lib.rs', 'pub const DATA: &str = include_str!("TARGET/included");\n'.replace('TARGET', str(p.target)))
    compare(p, lambda n: None, 'build', target=own, stored=False)
    # Settings that another file includes, and a package with the name of a folder of Cargo's.
    p = Project('values-names')
    write(p.dir / '.cargo/config.toml', 'include=[{path="more.toml"}]\n')
    write(p.dir / '.cargo/more.toml', f'[build]\ntarget-dir="{p.dir.parent}/chosen"\n')
    for f in ('other/Cargo.toml', 'app/Cargo.toml'):
        write(p.dir / f, (p.dir / f).read_text().replace('name="other"', 'name="out"') + ('[dependencies.out]\npath="../other"\n' if f.startswith('app') else ''))
    write(p.dir / 'other/build.rs', 'fn main() { println!("cargo:rerun-if-changed=build.rs"); }')
    subprocess.run([sdk / 'cargo', 'generate-lockfile'], cwd=p.dir, env=p.env, check=True, capture_output=True)
    p.target = p.dir.parent / 'chosen'
    p.settle()
    p.filled()
    p.hit()


def replaced():
    """The compiler becomes another one of the same version during the build: before a command that it had not begun, or after the last one has begun."""
    real = Path(subprocess.run([sdk / 'rustc', '--print', 'sysroot'], check=True, capture_output=True, text=True).stdout.strip())
    for how in ('script', 'linker'):
        p = Project(f'replaced-{how}')
        own = p.dir.parent / 'toolchain'
        (own / 'bin').mkdir(parents=True)
        (own / 'lib').mkdir()
        shutil.copy(real / 'bin/rustc', own / 'bin/rustc')
        for f in (real / 'lib').iterdir():
            # rustc looks for its folder around this one.
            if 'rustc_driver' in f.name:
                shutil.copy(f, own / 'lib' / f.name)
            else:
                (own / 'lib' / f.name).symlink_to(f)
        part, replace = own / 'lib/part', p.dir / 'replace'
        env = dict(RUSTC=str(own / 'bin/rustc'))
        if how == 'script':
            write(p.dir / 'other/build.rs', f'fn main() {{ println!("cargo:rerun-if-changed=build.rs"); if let Ok(n) = std::fs::read({str(replace)!r}) {{ std::fs::write({str(part)!r}, n).unwrap(); }} }}'.replace("'", '"'))
        else:
            (p.dir / 'other/src/lib.rs').unlink()
            write(p.dir / 'other/src/main.rs', 'fn main() {}\n')
            linker = p.dir.parent / 'linker'
            write(linker, f'#!/bin/sh\n[ -e {replace} ] && cat {replace} > {part}\nexec cc "$@"\n')
            linker.chmod(0o755)
            env['RUSTFLAGS'] = f'-Clinker={linker}'
        args = ('build', '-p', 'other')
        write(part, 'one')
        write(replace, 'two')
        p.settle()
        whole, _, _ = p.build(*args, **env)
        assert whole == ['whole_miss', 'whole_local'], (how, p.events())
        # Neither the new one nor the old one has a result of this build.
        for now in ('two', 'one'):
            write(part, now)
            write(replace, now)
            p.settle()
            p.miss(*args, **env)
        replace.unlink()
        p.settle()
        p.build(*args, **env)
        p.hit(*args, **env)


def surroundings():
    """What is outside of the project and nobody declares: libraries that Cargo doesn't know, and the sources of packages that it fetched."""
    # A library that only the compiler's options name.
    for how in ('extern', 'search'):
        for command in ('check', 'build'):
            p = Project(f'library-{how}-{command}')
            ext = p.dir.parent / 'ext'
            use = 'extern crate foo;\n' if how == 'search' else ''
            write(p.dir / 'other/src/lib.rs', use + '#[cfg(checked)] const _: () = assert!(foo::N == 1);\n')
            flags = f'--extern=foo={ext}/libfoo.rlib' if how == 'extern' else f'-L{ext}'

            def library(n):
                write(ext / 'foo.rs', f'pub const N: u32 = {n};\n')
                subprocess.run([sdk / 'rustc', '--crate-type=rlib', '--crate-name=foo', '-o', ext / 'libfoo.rlib', ext / 'foo.rs'], env=p.env, check=True)
            compare(p, library, command, '-p', 'other', RUSTFLAGS=f'{flags} --cfg=checked')
    # A package from a registry, and one from a repository.
    source = lambda n: f'pub const FETCHED: u32 = {n};\n'
    manifest = '[package]\nname="fetched"\nversion="1.0.0"\nedition="2021"\n'
    for kind in ('registry', 'git'):
        p = Project(f'fetched-{kind}')
        made = p.dir.parent / 'made/fetched-1.0.0'
        write(made / 'Cargo.toml', manifest)
        write(made / 'src/lib.rs', source(1))
        if kind == 'registry':
            registry = p.dir.parent / 'registry'
            package = registry / 'fetched-1.0.0.crate'
            registry.mkdir()
            with tarfile.open(package, 'w:gz') as archive:
                archive.add(made, made.name)
            digest = hashlib.sha256(package.read_bytes()).hexdigest()
            write(registry / 'index/fe/tc/fetched', json.dumps(dict(name='fetched', vers='1.0.0', deps=[], cksum=digest, features={}, yanked=False)) + '\n')
            write(p.dir / '.cargo/config.toml', f'[source.crates-io]\nreplace-with="here"\n[source.here]\nlocal-registry="{registry}"\n')
            named = '"1"'
        else:
            for args in (['init', '-q'], ['add', '.'], ['-c', 'user.name=a', '-c', 'user.email=a@a', 'commit', '-qm', 'a']):
                subprocess.run(['git', *args], cwd=made, env=p.env, check=True)
            named = '{git="file://' + str(made) + '"}'
        app = p.dir / 'app/Cargo.toml'
        write(app, app.read_text().replace('[dependencies]\n', f'[dependencies]\nfetched={named}\n'))
        write(p.dir / 'app/src/part.rs', 'pub const PART: u32 = fetched::FETCHED;\n')
        subprocess.run([sdk / 'cargo', 'fetch'], cwd=p.dir, env=p.env | dict(CARGO_NET_OFFLINE='false'), check=True, capture_output=True)
        found, = [f for f in (p.dir.parent / 'home/cargo' / kind).rglob('lib.rs')]
        compare(p, lambda n: write(found, source(n)), 'build')


def cancelled():
    """After Ctrl-C, or when `kiri` is killed, nothing more comes into the target folder."""
    p = Project('cancelled')
    # To fetch this takes a while.
    write(p.dir / 'low/build.rs', DECLARES.replace('fn main() {', """fn main() {
        let (mut n, mut all) = (1u64, Vec::new());
        while all.len() < 100_000_000 { n ^= n << 13; n ^= n >> 7; n ^= n << 17; all.extend(n.to_le_bytes()); }
        std::fs::write(std::env::var("OUT_DIR").unwrap() + "/large", all).unwrap();"""))
    p.settle()
    p.filled()
    want = p.program()
    names = lambda: sorted(f.name for f in p.target.iterdir()) if p.target.exists() else []
    late = 0
    for n, delay in enumerate(range(20, 400, 20)):
        p.empty()
        child = subprocess.Popen([kiri, 'build'], cwd=p.dir, env=p.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
        time.sleep(delay / 1000)
        if n % 2:
            child.send_signal(signal.SIGKILL)
        else:
            # So macOS says that it has just ended by itself.
            with contextlib.suppress(PermissionError):
                os.killpg(child.pid, signal.SIGINT)
        child.wait()
        first = names()
        p.run('finish')
        time.sleep(.3)
        assert names() == [n for n in first if not n.startswith('.kiri')], (delay, first, names())
        late += not first or first[0].startswith('.kiri')
    # Some of them came while it was being fetched.
    assert late, late
    p.run('build')
    assert p.program() == want


def kills():
    """Every `kiri` of a build is killed at some moment, and its Cargo a little later. The next build is right, and nothing stays."""
    p = Project('kills')
    # Other parts of this control run the same program.
    own = p.dir.parent / 'own/kiri'
    own.parent.mkdir()
    shutil.copy2(kiri, own)
    p.filled(program=own)
    want = p.program()
    # Cargo has used this folder, so it does not ask for the compiler's version again.
    shutil.rmtree(p.target / 'debug')
    p.log.unlink()
    p.run('build', program=own)
    p.run('finish')
    assert p.program() == want and not [e for e in p.events() if e['phase'].startswith('whole_')], p.events()
    listed = lambda: subprocess.run(['ps', '-axo', 'pid=,command='], capture_output=True, text=True).stdout.splitlines()
    for delay in range(0, 90, 3):
        p.empty()
        p.settle()
        child = subprocess.Popen([own, 'build'], cwd=p.dir, env=p.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
        time.sleep(delay / 1000)
        for line in listed():
            pid, _, command = line.strip().partition(' ')
            if command.split(' ')[0] == str(own):
                with contextlib.suppress(ProcessLookupError):
                    os.kill(int(pid), signal.SIGKILL)
        child.wait()
        time.sleep(.05)
        p.run('build', program=own)
        assert p.program() == want, delay
        p.run('finish')
        left = lambda: [f.name for f in p.target.iterdir() if f.name.startswith('.kiri')]
        if left():
            # One that started while the others were killed was still at work.
            p.run('build', program=own)
        assert not left(), (delay, left())


def losses():
    """A store that has lost something, a restore that is killed, and several builds at once."""
    p = Project('losses')
    p.filled()
    want = p.program()
    store = next(p.dir.parent.glob('home/**/kiri/store'))
    objects = sorted((store / 'objects').iterdir(), key=lambda o: o.stat().st_size)
    for n, spoil in enumerate([lambda o: o.unlink(), lambda o: o.write_bytes(b'damaged')] * 2):
        for o in objects[n::5]:
            if o.exists():
                spoil(o)
        p.empty()
        p.run('build')
        assert p.program() == want
        p.run('finish')
        left = [f.name for f in p.target.iterdir() if f.name.startswith('.kiri')]
        assert not left, left
    # Each build finds one that is damaged, deletes it and stores it again.
    assert any(p.build()[0] == ['whole_hit'] for _ in range(9)), p.events()
    p.hit()
    for delay in range(0, 60, 3):
        p.empty()
        child = p.start('build')
        time.sleep(delay / 1000)
        child.send_signal(signal.SIGKILL)
        child.communicate()
        p.run('build')
        assert p.program() == want
    for _ in range(5):
        p.empty()
        builds = [p.start('build') for _ in range(4)]
        for b in builds:
            _, err = b.communicate()
            assert b.returncode == 0, err
        assert p.program() == want
        out, err = p.run('build', '-v', program=sdk / 'cargo')
        assert 'Running' not in err, err
    p.hit()


side_by_side({f.__name__: f for f in (edits, commands, values, replaced, surroundings, kills, losses, folders, beside, hits)})
# Alone: nothing else takes the time that this one counts on.
cancelled()
shutil.rmtree(top)
print('a whole request comes back at once, and nothing else does')
