#!/usr/bin/env bash
# Offline C and fresh Cargo acceptance. Run against the installed (or relocated) prefix.
set -euo pipefail
fail() { printf 'accept: %s\n' "$*" >&2; exit 1; }
trap 'printf "accept: command failed at line %s\n" "$LINENO" >&2' ERR
[[ $# == 1 ]] || { echo 'usage: accept.sh PREFIX' >&2; exit 2; }
[[ -d $1 ]] || fail "prefix is not a directory: $1"
p=$(realpath "$1"); work=$(mktemp -d); trap 'rm -rf -- "$work"' EXIT
export LC_ALL=C PKG_CONFIG_PATH="$p/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}" LIBGIT2_STATIC=1 LIBGIT2_NO_VENDOR=1

version=$(pkg-config --modversion libgit2) || fail 'pkg-config cannot find libgit2'
[[ $version == 1.9.7 ]] || fail "expected libgit2 1.9.7, pkg-config found $version"
libdir=$(realpath "$(pkg-config --variable=libdir libgit2)")
[[ $libdir == "$p/lib" ]] || fail "pkg-config selected another libgit2: $libdir"
[[ -f $p/lib/libgit2.a ]] || fail 'missing lib/libgit2.a'
[[ -f $p/include/git2.h ]] || fail 'missing include/git2.h'
if compgen -G "$p/lib/libgit2.so*" >/dev/null; then fail 'prefix contains a shared libgit2'; fi

# Require a readable dynamic section: no NEEDED entries at all means nothing was checked.
no_shared_libgit2() {
  readelf -d "$1" >"$work/dynamic" || fail "readelf cannot read $1"
  grep -q '(NEEDED)' "$work/dynamic" || fail "no dynamic dependencies found in $1"
  if grep -q 'NEEDED.*libgit2\.so' "$work/dynamic"; then fail "$1 depends on libgit2.so"; fi
}

cd "$work"
cat >smoke.c <<'C'
#include <git2.h>
#include <stdio.h>
int main(void) { int a,b,c; git_repository *repo=0; git_libgit2_version(&a,&b,&c);
 printf("%d.%d.%d features=%d\n",a,b,c,git_libgit2_features());
 if(a!=1||b!=9||c!=7||(git_libgit2_features()&(GIT_FEATURE_HTTPS|GIT_FEATURE_SSH))) return 1;
 if(git_libgit2_init()<1||git_repository_init(&repo,"fresh-repository",1)) return 2;
 git_repository_free(repo);git_libgit2_shutdown();return 0; }
C
flags=$(pkg-config --cflags --static --libs libgit2) || fail 'pkg-config returned no link flags'
read -ra flags <<<"$flags"
cc smoke.c "${flags[@]}" -Wl,-t -o smoke >linked-files || fail 'cannot link the C program'
grep -F 'libgit2.a' linked-files >archives || fail 'the C program did not link libgit2.a'
while IFS= read -r f; do
  [[ $(realpath "$f") == "$p/lib/libgit2.a" ]] || fail "the C program linked another archive: $f"
done <archives
./smoke || fail 'the C program failed'
no_shared_libgit2 "$work/smoke"

mkdir src
printf '[package]\nname="prefix-accept"\nversion="0.1.0"\nedition="2021"\n[dependencies]\nlibgit2-sys={version="=0.18.8",default-features=false}\n[workspace]\n' >Cargo.toml
cat >src/lib.rs <<'RS'
#[test]
fn private_static_git_version() {unsafe { let (mut a,mut b,mut c)=(0,0,0); libgit2_sys::git_libgit2_version(&mut a,&mut b,&mut c);assert_eq!((a,b,c),(1,9,7)); assert_eq!(libgit2_sys::git_libgit2_features() & (2|4),0); }}
RS
unset RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER
export CARGO_TARGET_DIR="$work/target" CARGO_INCREMENTAL=0
cargo generate-lockfile --offline || fail 'cannot resolve libgit2-sys 0.18.8 offline'
cargo test --offline --locked --lib --no-run --message-format=json >messages || fail 'cannot build the Cargo test'

# Ask Cargo where its outputs are. The target directory layout differs between releases.
python3 -I - messages >outputs <<'PY' || fail 'unexpected Cargo build messages'
import json, sys
scripts, tests = [], []
for line in open(sys.argv[1], encoding='utf-8'):
    if not line.startswith('{'):
        continue
    m = json.loads(line)
    if m['reason'] == 'build-script-executed' and 'libgit2-sys' in m['package_id']:
        scripts.append(m)
    elif m['reason'] == 'compiler-artifact' and m['target']['name'] in ('prefix_accept', 'prefix-accept') and m['executable']:
        tests.append(m['executable'])
if len(scripts) != 1:
    sys.exit(f'accept: expected one libgit2-sys build script run, found {len(scripts)}')
if len(tests) != 1:
    sys.exit(f'accept: expected one test executable, found {len(tests)}')
if 'static=git2' not in scripts[0]['linked_libs']:
    sys.exit(f"accept: libgit2-sys did not link git2 statically: {scripts[0]['linked_libs']}")
print(scripts[0]['out_dir'])
print(tests[0])
PY
{ IFS= read -r out_dir && IFS= read -r test_bin; } <outputs || fail 'incomplete Cargo output paths'
[[ -d $out_dir ]] || fail "missing build script output directory: $out_dir"
[[ -f $test_bin && -x $test_bin ]] || fail "missing test executable: $test_bin"
compiled=$(find "$out_dir" -type f -print -quit)
[[ -z $compiled ]] || fail "the libgit2-sys build script produced files: $compiled"
no_shared_libgit2 "$test_bin"

cargo test --offline --locked --lib >cargo.out || { cat cargo.out; fail 'the Cargo test failed'; }
grep -F 'test private_static_git_version ... ok' cargo.out || fail 'the Cargo test did not run'
echo "accepted: $p"
