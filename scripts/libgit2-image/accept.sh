#!/usr/bin/env bash
# Offline C and fresh Cargo acceptance. Run against the installed (or relocated) prefix.
set -euo pipefail
[[ $# == 1 ]]; p=$(realpath "$1"); work=$(mktemp -d); trap 'rm -rf -- "$work"' EXIT
export LC_ALL=C PKG_CONFIG_PATH="$p/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}" LIBGIT2_STATIC=1 LIBGIT2_NO_VENDOR=1
[[ $(pkg-config --modversion libgit2) == 1.9.7 && $(realpath "$(pkg-config --variable=libdir libgit2)") == "$p/lib" ]]
[[ -f $p/lib/libgit2.a && -f $p/include/git2.h ]]; ! compgen -G "$p/lib/libgit2.so*" >/dev/null || exit 1
cd "$work"; cat > smoke.c <<'C'
#include <git2.h>
#include <stdio.h>
int main(void) { int a,b,c; git_repository *repo=0; git_libgit2_version(&a,&b,&c);
 printf("%d.%d.%d features=%d\n",a,b,c,git_libgit2_features());
 if(a!=1||b!=9||c!=7||(git_libgit2_features()&(GIT_FEATURE_HTTPS|GIT_FEATURE_SSH))) return 1;
 if(git_libgit2_init()<1||git_repository_init(&repo,"fresh-repository",1)) return 2;
 git_repository_free(repo);git_libgit2_shutdown();return 0; }
C
cc smoke.c $(pkg-config --cflags --static --libs libgit2) -Wl,-t -o smoke >linked-files
grep -F 'libgit2.a' linked-files | while IFS= read -r f; do test "$(realpath "$f")" = "$p/lib/libgit2.a" || exit 1; done
grep -qF 'libgit2.a' linked-files; ./smoke; readelf -d smoke > dynamic; if grep -q 'NEEDED.*libgit2\.so' dynamic; then exit 1; fi
mkdir src; printf '[package]\nname="prefix-accept"\nversion="0.1.0"\nedition="2021"\n[dependencies]\nlibgit2-sys={version="=0.18.8",default-features=false}\n[workspace]\n' >Cargo.toml
cat >src/lib.rs <<'RS'
#[test]
fn private_static_git_version() {unsafe { let (mut a,mut b,mut c)=(0,0,0); libgit2_sys::git_libgit2_version(&mut a,&mut b,&mut c);assert_eq!((a,b,c),(1,9,7)); assert_eq!(libgit2_sys::git_libgit2_features() & (2|4),0); }}
RS
unset RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER; export CARGO_TARGET_DIR="$work/target" CARGO_INCREMENTAL=0
cargo generate-lockfile --offline; cargo test --offline --locked --lib > cargo.out; grep -F 'test private_static_git_version ... ok' cargo.out
shopt -s nullglob; logs=(target/debug/build/libgit2-sys-*/output); [[ ${#logs[@]} == 1 ]]; grep -Fx 'cargo:rustc-link-lib=static=git2' "${logs[0]}"; test -z "$(find "${logs[0]%/*}/out" -type f -print -quit)"; bins=(target/debug/deps/prefix_accept-*); for f in "${bins[@]}"; do if [[ -x $f ]]; then readelf -d "$f" >dynamic; if grep -q 'NEEDED.*libgit2\.so' dynamic; then exit 1; fi; fi; done
