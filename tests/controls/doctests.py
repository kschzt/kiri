"""Doctests with Kiri: the same verdicts and messages as Cargo's own, restored or not.

    python3 -I doctests.py KIRI SDK_BIN

On Linux or macOS. Needs a C linker and nothing from the network. The folder for temporary files must be on the
same disk as the toolchain.
"""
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
from machine import MAC, TEMPORARY

worker, sdk = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()
top = Path(tempfile.mkdtemp(prefix='doctests-', dir=TEMPORARY)).resolve()
root = top / 'w'
target, store = root / 'target', top / 'store'

DOCS = '''//! ```
//! assert_eq!(NAME::one(), 1);
//! assert!(!std::env::var("LD_LIBRARY_PATH").unwrap_or_default().contains("kiri/rustdoc"));
//! assert!(std::env::var_os("RUSTDOC").is_none() && std::env::var_os("CARGO_BUILD_RUSTDOC").is_none());
//! ```

/// ```
/// let here = (file!(), line!());
/// assert!(here.0.ends_with("lib.rs") || here.0.contains("doctest"), "{here:?}");
/// assert_eq!(include_str!("../data").trim(), "data");
/// assert_eq!(option_env!("CONTROL"), option_env!("CONTROL"));
/// println!("{}", NAME::one());
/// ```
///
/// ```should_panic
/// panic!("as it should");
/// ```
///
/// ```should_panic
/// // This one fails.
/// ```
///
/// ```no_run
/// loop { NAME::one(); }
/// ```
///
/// ```no_run
/// let failed: u8 = "";
/// ```
///
/// ```ignore
/// not Rust
/// ```
///
/// ```compile_fail
/// let x: u8 = "";
/// ```
///
/// ```compile_fail,E0308
/// let x: u8 = "";
/// ```
///
/// ```compile_fail,E0277
/// // Another error than it says.
/// let x: u8 = "";
/// ```
///
/// ```compile_fail
/// // Compiles.
/// ```
///
/// ```
/// let failed: u8 = "";
/// ```
///
/// ```
/// assert_eq!(1, 2, "fails at run time");
/// ```
///
/// ```standalone_crate
/// #![allow(unused)]
/// #[derive(shape::Shape)]
/// struct S;
/// fn main() -> Result<(), String> { assert_eq!(S::SHAPE, 7); let unused = 1; Ok(()) }
/// ```
///
/// ```edition2018
/// let r#async = 1;
/// ```
pub fn one() -> i32 { VALUE }
'''


def write(p, text):
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(text)


def library(edition, value):
    write(root / f'e{edition}/src/lib.rs', DOCS.replace('NAME', f'e{edition}').replace('VALUE', str(value)))


def workspace():
    write(root / 'Cargo.toml', '[workspace]\nresolver = "2"\nmembers = ["e2021", "e2024", "shape", "built", "merged"]\n')
    write(root / 'data', 'data\n')
    for e in (2021, 2024):
        write(root / f'e{e}/Cargo.toml', f'[package]\nname = "e{e}"\nversion = "0.1.0"\nedition = "{e}"\n[dependencies]\nshape = {{ path = "../shape" }}\n')
        write(root / f'e{e}/data', 'data\n')
        library(e, 1)
    write(root / 'shape/Cargo.toml', '[package]\nname = "shape"\nversion = "0.1.0"\nedition = "2021"\n[lib]\nproc-macro = true\ndoctest = false\n')
    write(root / 'shape/src/lib.rs', '#[proc_macro_derive(Shape)] pub fn d(_: proc_macro::TokenStream) -> proc_macro::TokenStream { "impl S { const SHAPE: i32 = 7; }".parse().unwrap() }\n')
    # Edition 2024 makes one program of these, unless one does not compile.
    write(root / 'merged/Cargo.toml', '[package]\nname = "merged"\nversion = "0.1.0"\nedition = "2024"\n')
    write(root / 'merged/src/lib.rs', '/// ```\n/// assert_eq!(merged::two(), 2);\n/// ```\n///\n/// ```should_panic\n/// panic!();\n/// ```\n///\n/// ```\n/// assert_eq!(merged::two(), 3);\n/// ```\n///\n/// ```no_run\n/// loop {}\n/// ```\npub fn two() -> i32 { 2 }\n')
    # What a build script and an ordinary test see.
    write(root / 'built/Cargo.toml', '[package]\nname = "built"\nversion = "0.1.0"\nedition = "2021"\n')
    write(root / 'built/build.rs', 'fn main() { println!("cargo:rerun-if-env-changed=RUSTDOC"); println!("cargo:rustc-env=SEEN={}", std::env::var("RUSTDOC").unwrap()); assert!(std::env::var_os("CARGO_BUILD_RUSTDOC").is_none()); }\n')
    write(root / 'built/src/lib.rs', '#[test] fn seen() { println!("SEEN {} {:?}", env!("SEEN"), std::env::var_os("RUSTDOC")); }\n')


count = 0


def run(on, *args, raw=False, **extra):
    """Cargo's outcome: exit code, what it printed, and Kiri's events."""
    global count
    count += 1
    shutil.rmtree(target, ignore_errors=True)
    events = top / f'{count}.events'
    env = {k: v for k, v in os.environ.items() if not k.startswith(('CARGO', 'RUST', 'KIRI', 'CI'))}
    # As rustup sets it.
    env.update(PATH=f'{sdk}:/usr/bin:/bin', CARGO_HOME=str(top / 'home'), CARGO_TARGET_DIR=str(target), TMPDIR=str(top / 'tmp'), XDG_CACHE_HOME=str(top / 'cache'),
               CARGO_TERM_COLOR='never', RUST_TEST_THREADS='4', **({} if MAC else dict(LD_LIBRARY_PATH=str(sdk.parent / 'lib'))))
    if on:
        env.update(KIRI_LOCAL_STORE=str(store), KIRI_NATIVE_METRICS=str(events))
    env.update(extra)
    q = subprocess.run([worker if on else sdk / 'cargo', *(args or ('test', '--offline', '--no-fail-fast', '--workspace', '--', '--nocapture'))], cwd=root, env=env, capture_output=True, text=True)
    time.sleep(0.1)
    deadline = time.time() + 60
    lines = []
    while on and env.get('KIRI') != 'off' and time.time() < deadline:
        lines = [json.loads(line) for line in events.read_text().splitlines()] if events.exists() else []
        if any(e.get('phase') == 'session' for e in lines):
            break
        time.sleep(0.1)
    if raw:
        return q.returncode, q.stdout, q.stderr, lines
    return q.returncode, tidy(q.stdout), tidy(q.stderr), lines


def tidy(text):
    """Without times, random names and the order in which tests ended."""
    text = re.sub(r'rustdoctest\w+', 'rustdoctest', text)
    text = re.sub(r"(finished in|compilation took|merged doctests compilation took|all doctests ran in) [\d.]+s?|in [\d.]+s\b|thread '[^']*' \(\d+\)|\(\d+\) panicked", 'TIME', text)
    # rustdoc prints these without a line break after them.
    text = re.sub(r"(Couldn't compile the test\.|Test compiled successfully[^.]*\.|Test executable (?:failed \([^)]*\)|succeeded[^.]*)\.)", r'\1\n', text)
    return sorted(line for line in text.splitlines() if 'kiri:' not in line)


def doctests(events, what):
    return [e for e in events if e.get('phase') == f'library_{what}' and ('rust_out' in e.get('crate', '') or 'doctest_' in e.get('crate', ''))]


def places(events, what):
    """Which doctests: package, file and line. Several in one program have only the package."""
    return [(e['crate'], e.get('package'), e.get('input'), e.get('line')) for e in doctests(events, what)]


def same(got, want, what):
    if got[:3] != want[:3]:
        for g, w in zip(got[1:3], want[1:3]):
            print('exit', got[0], want[0], 'only with Kiri:', *(x for x in g if x not in w), sep='\n  ')
            print('only without:', *(x for x in w if x not in g), sep='\n  ')
        raise AssertionError(what)


try:
    (top / 'tmp').mkdir(parents=True)
    workspace()
    stock = run(False)
    text = '\n'.join(stock[1])
    assert stock[0] and text.count('... ok') > 10 and text.count('... FAILED') + text.count('- compile fail') > 5, text
    # What was just compiled is left to rustdoc. The next run finds the libraries and stores the doctests, and the
    # one after that compiles only what never succeeds.
    first = run(True)
    same(first, stock, 'first run')
    assert not doctests(first[3], 'published') and any(e['phase'] == 'library_published' for e in first[3]), first[3]
    second = run(True)
    same(second, stock, 'second run')
    stored = doctests(second[3], 'published')
    assert len(stored) > 10, second[3]
    again = run(True)
    same(again, stock, 'restored')
    assert len(doctests(again[3], 'hit')) == len(stored) and not doctests(again[3], 'published'), dict(stored=places(again[3], 'published'), restored=places(again[3], 'hit'))
    assert any(e['crate'] == 'doctest_bundle_2024' for e in doctests(again[3], 'hit')), again[3]
    # A change shows in the doctests of that crate, and those of the others are restored.
    library(2021, 2)
    want = run(False)
    assert want[1] != stock[1]
    got = run(True)
    same(got, want, 'changed')
    assert 0 < len(doctests(got[3], 'hit')) < len(stored) and not doctests(got[3], 'published'), dict(stored=places(got[3], 'published'), restored=places(got[3], 'hit'))
    got = run(True)
    same(got, want, 'changed, second run')
    assert 0 < len(doctests(got[3], 'published')) < len(stored), got[3]
    # Only a doctest reads this one.
    write(root / 'e2024/data', 'other\n')
    want = run(False)
    same(run(True), want, 'changed file')
    same(run(True), want, 'changed file, restored')
    # Why nothing was stored is told only to those who ask.
    write(root / 'e2024/src/lib.rs', (root / 'e2024/src/lib.rs').read_text() + '// An edit.\n')
    told = run(True, 'test', '--offline', '--doc', '-p', 'e2024', '-v', raw=True)[2]
    assert 'compiled the doctests of e2024: not stored: a library was compiled in this build' in told, told

    # Documentation, of one crate: with more, the last one writes the shared pages. Then everything where Kiri has to step aside.
    def docs(on, *more, **extra):
        r = run(on, 'doc', '--offline', '--no-deps', '-p', 'e2021', *more, **extra)
        assert r[0] == 0, r
        return r[:3], {str(p.relative_to(target)): p.read_bytes() for p in (target / 'doc').rglob('*') if p.is_file()}
    (said, kiri), (want_said, cargo) = docs(True), docs(False)
    assert said == want_said, (said, want_said)
    assert kiri == cargo, [p for p in {*kiri, *cargo} if kiri.get(p) != cargo.get(p)]
    want = run(False)
    same(run(True, KIRI='off'), want, 'off for all')
    # The user's own choice stays: here one that writes down that it ran.
    mine = top / 'mine'
    write(mine, f'#!/bin/sh\necho ran >> {top}/ran\nexec {sdk}/rustdoc "$@"\n')
    mine.chmod(0o755)
    for way in ('variable', 'file'):
        (top / 'ran').unlink(missing_ok=True)
        if way == 'file':
            write(root / '.cargo/config.toml', f'[build]\nrustdoc = "{mine}"\n')
        chosen = dict(RUSTDOC=str(mine)) if way == 'variable' else {}
        want = run(False, **chosen)
        got = run(True, **chosen)
        same(got, want, way)
        assert (top / 'ran').read_text().count('ran') >= 4 and not doctests(got[3], 'hit')
    shutil.rmtree(root / '.cargo')
    # A folder that something cleaned up is made again.
    want = run(False)
    links = list((top / 'cache').glob('kiri/rustdoc/*/lib/*'))
    assert links
    for p in links:
        p.unlink()
    got = run(True)
    same(got, want, 'folder')
    assert doctests(got[3], 'hit')
    # Where the toolchain cannot have another name, doctests compile as without Kiri.
    if not MAC and os.access('/dev/shm', os.W_OK) and os.stat('/dev/shm').st_dev != sdk.stat().st_dev:
        with tempfile.TemporaryDirectory(dir='/dev/shm') as other:
            got = run(True, XDG_CACHE_HOME=other)
            same(got, want, 'other disk')
            assert not doctests(got[3], 'hit') and not doctests(got[3], 'published'), got[3]
    print(f'doctests: passed; {len(stored)} compiles restored, {count} runs')
except BaseException:
    print('kept', top, file=sys.stderr)
    raise
shutil.rmtree(top)
