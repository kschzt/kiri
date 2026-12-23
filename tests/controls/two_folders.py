"""Results that two folders share, on Linux with a C compiler:

    python3 -I two_folders.py WORKER SDK_BIN [--jobs N] [--public CHECKOUT_A CHECKOUT_B CARGO_HOME [CARGO_ARG...]]

CARGO_HOME can be two folders joined by a colon, one for each checkout.

Builds a project in folder A with the worker, then in folder B from the same store.
Every file in B's target directory must be what plain Cargo makes in B. Without
--public the project is generated: crates that hide their folder in each way we know.
"""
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

args = sys.argv[1:]
worker, sdk = (Path(a).resolve(strict=True) for a in args[:2])
args = args[2:]
jobs = '4'
if args[:1] == ['--jobs']:
    jobs, args = args[1], args[2:]
top = Path(tempfile.mkdtemp(prefix='two-folders.')).resolve()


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


def generated():
    v = top / 'vendor'
    package(v / 'plain', 'plain', src__lib_rs='pub fn at()->&\'static str {file!()}\npub fn add<T: Into<u64>>(a: T)->u64 {a.into().checked_add(1).unwrap()}\n')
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
''', src__lib_rs='extern "C" {fn native_c(a: i32)->i32;}\npub fn one()->i32 {unsafe{native_c(1)}}\n')
    names = ['plain', 'includes', 'names', 'quiet', 'reads', 'expands', 'hashes', 'computes', 'native']
    a = top / 'a'
    write(a / 'Cargo.toml', '[workspace]\nresolver="2"\nmembers=["member","app"]\n[profile.release]\ndebug=1\n[profile.fat]\ninherits="release"\nlto="fat"\n')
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
    println!("{} {} {}", expands::text(), expands::hash() ^ hashes::hash() ^ computes::hash(), native::one());
}
''')
    home = top / 'home'
    write(home / 'config.toml', f'[source.crates-io]\nreplace-with="v"\n[source.v]\ndirectory="{v}"\n')
    subprocess.run([sdk / 'cargo', 'generate-lockfile', '--offline'], cwd=a, check=True, env=dict(PATH=f'{sdk}:/usr/bin:/bin', CARGO_HOME=str(home), HOME=str(top)))
    b = top / 'some-other/and-longer-folder'
    shutil.copytree(a, b)
    return a, b, home, [[], ['--release'], ['--profile', 'fat']]


def build(ws, home, extra, store=None):
    target = ws / 'target'
    shutil.rmtree(target, ignore_errors=True)
    events = top / 'events'
    events.unlink(missing_ok=True)
    env = dict(PATH=f'{sdk}:/usr/bin:/bin', HOME=str(top), CARGO_HOME=str(home), RUSTC=str(sdk / 'rustc'), CARGO_INCREMENTAL='0', CARGO_BUILD_JOBS=jobs, TMPDIR=str(top))
    env.update({k: v for k, v in os.environ.items() if k.startswith('CARGO_PROFILE_') or k == 'RUSTC_BOOTSTRAP'})
    if store:
        env.update(RUSTC_WRAPPER=str(worker), KIRI_RUNNER_MODE='combined', KIRI_STORE_URL=f'file://{store}', KIRI_NATIVE_METRICS=str(events))
    spent = lambda: sum(resource.getrusage(resource.RUSAGE_CHILDREN)[:2])
    began, before = time.monotonic(), spent()
    q = subprocess.run([sdk / 'cargo', 'build', '--offline', '--locked', *extra], cwd=ws, env=env, capture_output=True, text=True)
    # Seconds that passed, and seconds of processor time.
    took = round(time.monotonic() - began, 1), round(spent() - before, 1)
    assert q.returncode == 0, q.stderr[-4000:]
    # Uploads go on after Cargo ends.
    while subprocess.run(['pgrep', '-f', str(worker)], capture_output=True).returncode == 0:
        time.sleep(.2)
    seen = [json.loads(l) for l in events.read_text().splitlines()] if events.exists() else []
    return took, seen, contents(target)


def contents(target):
    """Everything a build leaves, apart from Cargo's own records of times."""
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
            if data.startswith(b'#!/bin/sh\n# Placed by kiri-build-worker'):
                [program] = p.parent.glob('*.program')
                data = program.read_bytes()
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
        runs = [args[4:]]
    else:
        a, b, home, runs = generated()
        homes = [home]
    for extra in runs:
        plain, _, want = build(b, homes[-1], extra)
        # What plain Cargo itself does not repeat says nothing about the worker.
        _, _, again = build(b, homes[-1], extra)
        unstable = {n for n in want if want[n] != again.get(n)}
        # Some leave files with random names.
        random = {os.path.dirname(n) for n in set(want) ^ set(again)}
        store = top / 'store'
        shutil.rmtree(store, ignore_errors=True)
        store.mkdir()
        fill, first, _ = build(a, homes[0], extra, store)
        hit, second, got = build(b, homes[-1], extra, store)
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
            if e.get('phase') in ('library_bound', 'script_bound'):
                k = e['phase'].split('_')[0] + ' ' + ('+'.join(e['bound']) or 'nothing')
                bound[k] = bound.get(k, 0) + 1
        print(json.dumps(dict(args=extra, plain_s=plain, fill_s=fill, other_folder_s=hit,
              files=len(names), unstable=sorted(unstable), wrong=len(wrong), built_here_and_other=timing, bound=bound,
              units=count(second, 'library_hit', 'library_miss'), units_restored=count(second, 'library_hit'),
              scripts=count(second, 'script_hit', 'script_miss'), scripts_restored=count(second, 'script_hit'),
              not_restored=crates(second, 'library_miss') + ['run:' + n for n in crates(second, 'script_miss')],
              kept_local=crates(second, 'library_local') + crates(second, 'script_local'))), flush=True)
        for n in wrong[:20]:
            print('  WRONG', n, 'missing' if n not in got else 'extra' if n not in want else 'differs')
        assert not wrong
        # A script's result belongs to the folder of its package, which is in the Cargo home.
        assert count(second, 'library_hit') and (count(second, 'script_hit') or len(set(homes)) > 1)
        if args[:1] != ['--public']:
            made = subprocess.run([b / 'target' / ({'--release': 'release', '--profile': 'fat'}.get(extra[0]) if extra else 'debug') / 'app'], capture_output=True, text=True).stdout
            assert str(a) + '/' not in made and str(b / 'target') in made, made
            for n in ('plain', 'quiet', 'reads'):
                assert n not in crates(second, 'library_miss'), n
    shutil.rmtree(top)
    print('ok')


main()
