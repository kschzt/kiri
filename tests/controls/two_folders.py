"""Results that two folders share, on Linux or macOS with a C compiler:

    python3 -I two_folders.py WORKER SDK_BIN [--jobs N] [--remote URL INSTANCE] [--public CHECKOUT_A CHECKOUT_B CARGO_HOME [CARGO_ARG...]]

CARGO_HOME can be two folders joined by a colon, one for each checkout.

Builds a project in folder A with the worker, then in folder B from the same store.
Every file in B's target directory must be what plain Cargo makes in B. Without
--public the project is generated: crates that hide their folder in each way we know.

With --remote the results are at a REAPI service, and what it lacks is built there. A worker
must give each unit of folder A the key and the bound folders that this machine gives it.
This needs workers with user namespaces: elsewhere a library gets another crate hash.
"""
import ctypes
import hashlib
import json
import os
from pathlib import Path
import resource
import shutil
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from machine import CRS, MAC, TEMPORARY, running

args = sys.argv[1:]
worker, sdk = (Path(a).resolve(strict=True) for a in args[:2])
args = args[2:]
# `kiri` starts Cargo itself; any other name is only the compiler wrapper.
front = worker if worker.name == 'kiri' else sdk / 'cargo'
jobs = '4'
if args[:1] == ['--jobs']:
    jobs, args = args[1], args[2:]
remote = {}
if args[:1] == ['--remote']:
    remote, args = dict(KIRI_STORE_URL=args[1], KIRI_STORE_INSTANCE=args[2], KIRI_REMOTE='on'), args[3:]
if not MAC:
    # PR_SET_CHILD_SUBREAPER: what a child leaves running becomes ours.
    ctypes.CDLL(None).prctl(36, 1, 0, 0, 0)
top = Path(tempfile.mkdtemp(prefix='two-folders.', dir=TEMPORARY)).resolve()


def write(p, text):
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(text)


def package(d, name, deps='', manifest='', **files):
    write(d / 'Cargo.toml', f'[package]\nname="{name}"\nversion="1.0.0"\nedition="2021"\n{manifest}\n[dependencies]\n{deps}')
    for n, text in files.items():
        write(d / n.replace('__', '/').replace('_rs', '.rs').replace('c_c', 'c.c'), text)
    # A package of a directory source, which Cargo treats like one from a registry.
    write(d / '.cargo-checksum.json', '{"files":{},"package":null}')


HASH = 'fn h(s: String)->u64 {s.bytes().fold(7, |a, b| (a ^ b as u64).wrapping_mul(1099511628211))}\n'


OTHER_HOME = '--cfg other_home'
REMOTE = 'remote'
turn = 0


def generated():
    home = top / 'home'
    v = home / 'registry/src/v'
    package(v / 'plain', 'plain', src__lib_rs=f'// A comment, which changes nothing: {top}/a/target\n' + 'pub fn at()->&\'static str {file!()}\npub fn add<T: Into<u64>>(a: T)->u64 {a.into().checked_add(1).unwrap()}\n')
    script = 'fn main() {let o = std::env::var("OUT_DIR").unwrap(); std::fs::write(o + "/gen.rs", "pub fn made()->u64 {5}").unwrap(); println!("cargo:rerun-if-changed=build.rs");}\n'
    package(v / 'includes', 'includes', build_rs=script, src__lib_rs='include!(concat!(env!("OUT_DIR"), "/gen.rs"));\n')
    package(v / 'names', 'names', build_rs=script, src__lib_rs='#[inline(never)] pub fn same(s: &str)->bool {s == env!("OUT_DIR")}\npub fn dir()->String {env!("OUT_DIR").to_owned()}\n')
    package(v / 'quiet', 'quiet', 'plain="1"\n', build_rs='fn main() {println!("cargo:rerun-if-changed=build.rs"); println!("cargo:rustc-cfg=quiet"); println!("cargo:rustc-check-cfg=cfg(quiet)");}\n',
            src__lib_rs='#[cfg(quiet)] pub fn two()->u64 {plain::add(1u8)}\n')
    package(v / 'reads', 'reads', manifest='[lib]\nproc-macro=true', src__lib_rs='use proc_macro::TokenStream;\n' + HASH + '''
fn var(t: TokenStream)->String {std::env::var(t.to_string()).unwrap_or_default()}
#[proc_macro] pub fn text(t: TokenStream)->TokenStream {format!("{:?}", var(t)).parse().unwrap()}
#[proc_macro] pub fn hash(t: TokenStream)->TokenStream {h(var(t)).to_string().parse().unwrap()}
#[proc_macro] pub fn here(_: TokenStream)->TokenStream {h(std::env::current_dir().unwrap().display().to_string()).to_string().parse().unwrap()}
''')
    package(v / 'expands', 'expands', 'reads="1"\n', build_rs=script, src__lib_rs='''
#[inline(never)] pub fn text()->String {reads::text!(OUT_DIR).to_owned()}
pub fn hash()->u64 {reads::hash!(OUT_DIR) ^ reads::hash!(CARGO_MANIFEST_DIR) ^ reads::here!()}
''')
    # These depend on a folder but do not contain it.
    package(v / 'hashes', 'hashes', 'reads="1"\n', build_rs=script, src__lib_rs='pub fn hash()->u64 {reads::hash!(OUT_DIR)}\n')
    package(v / 'computes', 'computes', build_rs=script, src__lib_rs='''
const fn h(b: &[u8])->u64 {let (mut i, mut a) = (0, 7u64); while i < b.len() {a = (a ^ b[i] as u64).wrapping_mul(1099511628211); i += 1;} a}
const HASH: u64 = h(env!("OUT_DIR").as_bytes());
pub fn hash()->u64 {HASH}
''')
    package(v / 'native', 'native', c_c='#include <assert.h>\nint native_c(int a) {assert(a); return a;}\n', build_rs='''use std::process::Command;
fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/made.h"), "#define MADE 1\\n").unwrap();
    assert!(Command::new("cc").args(["-O2", "-g", "-gz=zlib", "-c", "c.c", "-include"]).arg(format!("{out}/made.h")).arg("-o").arg(format!("{out}/c.o")).status().unwrap().success());
    assert!(Command::new("ar").args(["crsD"]).arg(format!("{out}/libnativec.a")).arg(format!("{out}/c.o")).status().unwrap().success());
    println!("cargo:rerun-if-changed=c.c");
    println!("cargo:rustc-link-search=native={out}");
    println!("cargo:rustc-link-lib=static=nativec");
}
'''.replace('crsD', CRS).replace('"-gz=zlib", ', '' if MAC else '"-gz=zlib", '), src__lib_rs='extern "C" {fn native_c(a: i32)->i32;}\npub fn one()->i32 {unsafe{native_c(1)}}\n')
    # The same for a build script.
    package(v / 'digests', 'digests', build_rs=HASH + 'fn main() {println!("cargo:rerun-if-changed=build.rs"); println!("cargo:rustc-env=DIGEST={}", h(std::env::var("OUT_DIR").unwrap()));}\n',
            src__lib_rs='pub fn hash()->&\'static str {env!("DIGEST")}\n')
    # Its own path, in the program that the script is.
    package(v / 'located', 'located', build_rs=HASH.replace('fn h(s: String)', 'const fn at(b: &[u8])->u64 {let (mut i, mut a) = (0, 7u64); while i < b.len() {a = (a ^ b[i] as u64).wrapping_mul(1099511628211); i += 1;} a}\nconst AT: u64 = at(file!().as_bytes());\n#[allow(dead_code)] fn h(s: String)')
            + 'fn main() {println!("cargo:rerun-if-changed=build.rs"); println!("cargo:rustc-env=AT={AT}");}\n', src__lib_rs='pub fn at()->&\'static str {env!("AT")}\n')
    names = ['plain', 'includes', 'names', 'quiet', 'reads', 'expands', 'hashes', 'computes', 'native', 'digests', 'located']
    a = top / 'a'
    write(a / 'Cargo.toml', '[workspace]\nresolver="2"\nmembers=["member","app","alone","leaf","hollow"]\n[profile.release]\ndebug=1\n[profile.fat]\ninherits="release"\nlto="fat"\n[profile.split]\ninherits="dev"\nsplit-debuginfo="unpacked"\n[profile.bare]\ninherits="dev"\ndebug=0\n[profile.options]\ninherits="release"\npanic="abort"\noverflow-checks=true\ndebug-assertions=true\ncodegen-units=4\nstrip="debuginfo"\n')
    # The probe's metadata holds a hash of the directory the script runs in.
    probe = '''use std::{io::Write, process::{Command, Stdio}};
fn main() {
    let mut c = Command::new(std::env::var("RUSTC").unwrap()).args(["--crate-name", "probe", "--crate-type", "lib", "--emit=metadata", "--out-dir"])
        .arg(std::env::var("OUT_DIR").unwrap()).arg("-").stdin(Stdio::piped()).spawn().unwrap();
    c.stdin.take().unwrap().write_all(b"pub fn f() {}").unwrap();
    assert!(c.wait().unwrap().success());
    println!("cargo:rerun-if-changed=build.rs");
}
'''
    package(a / 'member', 'member', 'reads="1"\n', build_rs=probe, src__lib_rs='pub fn at()->&\'static str {env!("CARGO_MANIFEST_DIR")}\npub fn hash()->u64 {reads::hash!(CARGO_MANIFEST_DIR) ^ reads::here!()}\n')
    package(a / 'app', 'app', 'member={path="../member"}\n' + ''.join(f'{n}="1"\n' for n in names), src__main_rs='''
fn main() {
    println!("{} {} {}", member::at(), member::hash(), plain::at());
    println!("{} {} {}", names::dir(), names::same("x"), includes::made() + quiet::two());
    println!("{} {}", digests::hash(), located::at());
    println!("{} {} {}", expands::text(), expands::hash() ^ hashes::hash() ^ computes::hash(), native::one());
}
''')
    # A condition on the folder, which leaves no trace of it.
    condition = 'fn main() {let o = std::env::var("OUT_DIR").unwrap(); let t = &o[..o.find("/target/").unwrap() + 7]; println!("cargo:rerun-if-changed=build.rs"); println!("cargo:rustc-cfg=root=\\"{t}\\"");}\n'
    package(v / 'chooses', 'chooses', build_rs=condition, src__lib_rs='#![allow(unexpected_cfgs)]\npub fn here()->u8 {\n#[cfg(not(root="ROOT"))] {return 2;}\n#[allow(unreachable_code)] 1}\n'.replace('ROOT', str(a / 'target')))
    # Nothing below it names the workspace, so only options can.
    package(a / 'alone', 'alone', 'plain="1"\nchooses="1"\n', src__main_rs='fn main() {println!("{} {}", plain::add(1u8), chooses::here());}\n')
    package(a / 'leaf', 'leaf', 'user={path="%s"}\n' % (top / 'user'), src__lib_rs='pub fn at()->&\'static str {file!()}\n')
    # Its metadata holds a hash of the directory rustc runs in, and no path.
    package(a / 'hollow', 'hollow', src__lib_rs='')
    # Both folders use this one, and get a warning that quotes the path.
    package(top / 'outside', 'outside', src__lib_rs='#[deprecated(note = "quoted %s")]\npub fn old() {}\npub fn f() {\n    let quoted = "%s";\n}\n' % (a / 'target', a / 'target'))
    # One that uses it gets a warning with a path that no source of its own has.
    package(top / 'user', 'user', 'outside={path="../outside"}\n', src__lib_rs='pub fn f() {outside::old()}\n')
    write(home / 'config.toml', f'[source.crates-io]\nreplace-with="v"\n[source.v]\ndirectory="{v}"\n')
    subprocess.run([sdk / 'cargo', 'generate-lockfile', '--offline'], cwd=a, check=True, env=dict(PATH=f'{sdk}:/usr/bin:/bin', CARGO_HOME=str(home), HOME=str(top)))
    b = top / 'some-other/and-longer-folder'
    shutil.copytree(a, b)
    feature = '+sse3' if os.uname().machine == 'x86_64' else '+crc'
    options = f'-Ctarget-cpu=native -Ctarget-feature={feature} -Cforce-frame-pointers=yes -Clinker=cc -Clink-arg=-Wl,{"-dead_strip" if MAC else "--as-needed"}'
    other = top / 'home-of-b'
    shutil.copytree(home, other)
    write(other / 'config.toml', (home / 'config.toml').read_text().replace(str(home), str(other)))
    libraries = ['plain', 'quiet']
    # Arguments, RUSTFLAGS, and crates that the second folder must restore.
    runs = [
        ([], '', [*libraries, 'reads']),
        (['--release'], '', [*libraries, 'reads']),
        (['check'], '', [*libraries, 'reads']),
        (['--profile', 'fat'], '', [*libraries, 'reads']),
        # A library names its own debug file, which is in the target directory.
        (['--profile', 'split'], '', ['reads']),
        # An option for the linker keeps what is linked where it was made.
        (['--profile', 'options'], options, libraries),
        # A compressed list of files, and the way from the output to the toolchain.
        (['--profile', 'bare'], '-Cinstrument-coverage', []),
        (['--profile', 'bare'], '-Crpath -Cprefer-dynamic', []),
        # Both folders are inside the one that the compiler replaces.
        ([], f'--remap-path-prefix={top}=/x', libraries),
        # The compiler replaces each checkout itself, so what it makes of them is the same.
        (['check'], '--remap-path-prefix={ws}=/x', ['leaf', 'hollow']),
        (['clippy'], '--remap-path-prefix={ws}=/x', ['leaf', 'hollow']),
        # Each checkout has a Cargo home of its own, replaced as with `trim-paths`.
        ([], '--remap-path-prefix={home}/registry/src=/cargo/registry', libraries),
        # The same without. A script's program contains its own path or was made from it.
        (['--profile', 'bare'], OTHER_HOME, []),
    ]
    unstable = subprocess.run([sdk / 'cargo', '-Z', 'help'], capture_output=True, text=True, env=dict(PATH='/usr/bin:/bin', HOME=str(top), RUSTC_BOOTSTRAP='1')).stdout
    # Metadata only in a file of its own, which nightly Cargo does by default.
    apart = [o for name, o in (('-Z no-embed-metadata', '-Zno-embed-metadata'), ('-Z embed-metadata', '-Zembed-metadata=no')) if name in unstable]
    runs += [([o], '', [*libraries, 'reads']) for o in apart]
    if MAC:
        # What is linked there names its object files, which are in the target directory.
        # A library does not.
        runs = [(extra, flags, [n for n in shared if n != 'reads'] or (libraries if 'split' in extra else [])) for extra, flags, shared in runs]
    return a, b, home, other, runs


def turns(home):
    """Two worktrees that differ in which files they have, built in turn."""
    script = 'fn main() {for e in std::fs::read_dir("src").unwrap() {println!("cargo:rerun-if-changed={}", e.unwrap().path().display());}}\n'
    both = [top / 'turns' / n for n in ('one', 'two')]
    for d in both:
        package(d, 'app', 'dep={path="dep"}\n', '[workspace]\n', src__main_rs='fn main() {dep::f()}\n')
        package(d / 'dep', 'dep', build_rs=script, src__lib_rs='mod other;\npub fn f() {}\n', src__other_rs='mod deep;\n' if d == both[0] else '')
        subprocess.run([sdk / 'cargo', 'generate-lockfile', '--offline'], cwd=d, check=True, env=dict(PATH=f'{sdk}:/usr/bin:/bin', CARGO_HOME=str(home), HOME=str(top)))
    write(both[0] / 'dep/src/other/deep.rs', '')
    store = top / 'store-turns'
    store.mkdir()
    for n, d in enumerate(both * 2):
        _, seen, _, _ = build(d, home, [], '', store)
        missed = [e.get('crate') or e.get('package') for e in seen if e.get('phase') in ('library_miss', 'script_miss')]
        assert n < 2 or not missed, (d, missed)


def build(ws, home, extra, flags, store=None):
    flags = flags.replace('{home}', str(home)).replace('{ws}', str(ws))
    if remote:
        # Not what the runs before this one built.
        flags += f' --cfg run{turn}'
    target = ws / 'target'
    shutil.rmtree(target, ignore_errors=True)
    events = top / 'events'
    events.unlink(missing_ok=True)
    env = dict(PATH=f'{sdk}:/usr/bin:/bin', HOME=str(top), CARGO_HOME=str(home), RUSTC=str(sdk / 'rustc'), CARGO_INCREMENTAL='0', CARGO_BUILD_JOBS=jobs, TMPDIR=str(top), RUSTFLAGS=flags, ZERO_AR_DATE='1')
    if extra and extra[0].startswith('-Z'):
        env['RUSTC_BOOTSTRAP'] = '1'
    if remote:
        # With coverage, scripts and macros would add a file to their package here, but not there.
        env['LLVM_PROFILE_FILE'] = str(top / 'profiles/%p')
    env.update({k: v for k, v in os.environ.items() if k.startswith('CARGO_PROFILE_') or k == 'RUSTC_BOOTSTRAP'})
    if store:
        env.update(RUSTC_WRAPPER=str(worker), KIRI_NATIVE_METRICS=str(events))
        env.update(remote if store == REMOTE else dict(KIRI_LOCAL_STORE=str(store)))
    check = extra[:1] in (['check'], ['clippy'])
    spent = lambda: sum(resource.getrusage(resource.RUSAGE_CHILDREN)[:2])
    began, before = time.monotonic(), spent()
    q = subprocess.run([front if store else sdk / 'cargo', extra[0] if check else 'build', '--offline', '--locked', *extra[check:]], cwd=ws, env=env, capture_output=True, text=True)
    wall = time.monotonic() - began
    assert q.returncode == 0, q.stderr[-4000:]
    # Uploads go on after Cargo ends, as children of this process.
    try:
        while True:
            os.wait()
    except ChildProcessError:
        pass
    while MAC and store and running(program=worker):
        time.sleep(0.1)
    # Seconds that passed, and seconds of processor time.
    took = round(wall, 1), round(spent() - before, 1)
    seen = [json.loads(l) for l in events.read_text().splitlines()] if events.exists() else []
    # What a warning quotes.
    quoted = [l for l in q.stderr.splitlines() if 'quoted' in l]
    return took, seen, contents(target), quoted


def published(events):
    """The key and the bound folders of every unit that was stored."""
    units = {}
    for e in events:
        if e.get('phase') in ('library_published', 'script_published'):
            units.setdefault((e['phase'], e.get('crate') or e['package']), []).append((e['key'], e['bound']))
    return {name: sorted(all) for name, all in units.items()}


def contents(target):
    """Everything a build leaves, apart from Cargo's own records of times."""
    launcher = worker.read_bytes()
    found = {}
    for d, dirs, files in os.walk(target):
        dirs[:] = [n for n in dirs if n not in ('.fingerprint', 'incremental', 'fingerprint')]
        for n in files:
            p = Path(d) / n
            if n in ('.cargo-lock', '.rustc_info.json', 'invoked.timestamp', '.cargo-build-lock', '.cargo-artifact-lock') or p.is_symlink():
                continue
            if n.endswith('.program'):
                continue
            data = p.read_bytes()
            # The launcher of a build script stands in for the program beside it.
            if data == launcher:
                data = next(p.parent.glob('*.program')).read_bytes()
            # Scripts that compile C in parallel print in another order each time, and
            # the cc crate prints the name of the wrapper.
            if n in ('output', 'stdout', 'stderr'):
                data = b'\n'.join(sorted(l for l in data.splitlines() if not l.startswith(b'RUSTC_WRAPPER = ')))
            found[str(p.relative_to(target))] = hashlib.sha256(data).hexdigest()
    return found


def main():
    if args[:1] == ['--public']:
        a, b = (Path(p).resolve(strict=True) for p in args[1:3])
        homes = [Path(p).resolve(strict=True) for p in args[3].split(':')]
        runs = [(args[4:], '', ['any crate'])]
    else:
        a, b, home, other, runs = generated()
    global turn
    for turn, (extra, flags, shared) in enumerate(runs):
        if args[:1] != ['--public']:
            homes = [home, other] if '{home}' in flags or flags == OTHER_HOME else [home]
        plain, _, want, says = build(b, homes[-1], extra, flags)
        # What plain Cargo itself does not repeat says nothing about the worker.
        _, _, again, _ = build(b, homes[-1], extra, flags)
        unstable = {n for n in want if want[n] != again.get(n)}
        # Some leave files with random names.
        random = {os.path.dirname(n) for n in set(want) ^ set(again)}
        store = top / 'store'
        shutil.rmtree(store, ignore_errors=True)
        store.mkdir()
        fill, first, _, _ = build(a, homes[0], extra, flags, store)
        if remote:
            here, store = published(first), REMOTE
            fill, first, _, _ = build(a, homes[0], extra, flags, store)
            there = published(first)
            assert here and here == there, [(k, here.get(k), there.get(k)) for k in here | there if here.get(k) != there.get(k)]
        hit, second, got, said = build(b, homes[-1], extra, flags, store)
        names = sorted(set(want) | set(got))
        wrong = [n for n in names if want.get(n) != got.get(n) and n not in unstable
                 and not (n not in want and os.path.dirname(n) in random)]
        # rustc opens every file in the dependency directory whose name begins like a
        # crate it looks for, and may then order its metadata differently. So a library
        # that rustc compiled here, from the right inputs, can depend on the timing.
        built = {e['crate'] for e in second if e.get('phase') == 'library_miss'}
        timing = [n for n in wrong if n.endswith(('.rlib', '.rmeta')) and Path(n).name[3:].split('.')[0].rsplit('-', 1)[0] in built]
        wrong = [n for n in wrong if n not in timing]
        count = lambda events, *phases: sum(e.get('phase') in phases for e in events)
        crates = lambda events, phase: sorted({e.get('crate') or e.get('package') for e in events if e.get('phase') == phase})
        bound = {}
        for e in first:
            if e.get('phase') in ('library_published', 'script_published'):
                k = e['phase'].split('_')[0] + ' ' + ('+'.join(e['bound']) or 'nothing')
                bound[k] = bound.get(k, 0) + 1
        print(json.dumps(dict(args=extra, flags=flags, plain_s=plain, fill_s=fill, other_folder_s=hit,
              files=len(names), unstable=sorted(unstable), wrong=len(wrong), built_here_and_other=timing, bound=bound,
              units=count(second, 'library_hit', 'library_miss'), units_restored=count(second, 'library_hit'),
              remote=count(first + second, 'library_remote'),
              scripts=count(second, 'script_hit', 'script_miss'), scripts_restored=count(second, 'script_hit'),
              not_restored=crates(second, 'library_miss') + ['run:' + n for n in crates(second, 'script_miss')],
              kept_local=crates(second, 'library_local') + crates(second, 'script_local'))), flush=True)
        if remote:
            # All that was compiled went to a worker, but for code for this machine's processor and
            # macros that are instrumented: those read where to write what they counted.
            fine = ("this machine's processor", '.profraw', 'LLVM_PROFILE_FILE')
            ran = first + second
            here = [e for e in ran if e.get('phase') == 'library_remote_declined']
            unexpected = [(e['crate'], e['reason']) for e in here if not any(f in e['reason'] for f in fine)]
            built, there = count(ran, 'library_published'), count(ran, 'library_remote')
            assert not unexpected and built and there == built - len(here), (built, there, len(here), unexpected)
        for n in wrong[:20]:
            print('  WRONG', n, 'missing' if n not in got else 'extra' if n not in want else 'differs')
        assert not wrong
        assert said == says and (says or args[:1] == ['--public']), (says, said)
        # A script was told its folders, so it runs again.
        assert not count(second, 'script_hit')
        assert bool(count(second, 'library_hit')) == bool(shared)
        for n in shared:
            assert n not in crates(second, 'library_miss'), n
        if args[:1] != ['--public'] and not {'check', 'clippy'} & set(extra):
            assert ('split' in extra) == any(n.endswith('.dwo') for n in got) or MAC
            # With `rpath`, nightly programs don't find it under plain Cargo either.
            library = subprocess.run([sdk / 'rustc', '--print', 'target-libdir'], capture_output=True, text=True, check=True).stdout.strip()
            made = subprocess.run([b / 'target' / (extra[-1].strip('-') if extra and not extra[0].startswith('-Z') else 'debug') / 'app'], capture_output=True, text=True, env={'DYLD_LIBRARY_PATH' if MAC else 'LD_LIBRARY_PATH': library}).stdout
            assert str(a) + '/' not in made and str(b / 'target') in made, made
    if args[:1] != ['--public']:
        turns(home)
    shutil.rmtree(top)
    print('ok')


main()
