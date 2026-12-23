#!/usr/bin/env bash
# Offline, native Linux image component. Does not install into the host SDK.
set -euo pipefail
[[ $# == 2 ]] || { echo 'usage: build.sh LIBGIT2_SYS.crate NEW_ABSOLUTE_PREFIX' >&2; exit 2; }
crate=$(realpath "$1"); prefix=$2
[[ $prefix == /* && $prefix != / && ! -e $prefix && ! -L $prefix ]] || { echo 'prefix must be a new absolute directory' >&2; exit 2; }
[[ $(uname -s) == Linux ]]; case "$(uname -m):$(cc -dumpmachine)" in x86_64:x86_64-linux-gnu|aarch64:aarch64-linux-gnu) ;; *) echo 'requires native GNU/Linux compiler (amd64 or arm64)' >&2; exit 2;; esac
printf '%s  %s\n' 7f7c568b25d7489bc3fb2988ed69ab111d2944d2f5fec3d5c987fe545ea97b50 "$crate" | sha256sum --strict -c -
work=$(mktemp -d); trap 'rm -rf -- "$work"' EXIT
umask 022; export LC_ALL=C SOURCE_DATE_EPOCH=0
unset CFLAGS CPPFLAGS CXXFLAGS LDFLAGS CMAKE_PREFIX_PATH CMAKE_TOOLCHAIN_FILE DESTDIR
mkdir "$work/src"; tar --no-same-owner -xzf "$crate" -C "$work/src"
pkg=$work/src/libgit2-sys-0.18.8+1.9.7
cmake -S "$pkg/libgit2" -B "$work/build" -G 'Unix Makefiles' \
  -DCMAKE_C_COMPILER="$(command -v cc)" -DCMAKE_C_FLAGS="-ffile-prefix-map=$work=/usr/src/libgit2-image" \
  -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX="$prefix" -DCMAKE_INSTALL_LIBDIR=lib \
  -DCMAKE_POSITION_INDEPENDENT_CODE=ON -DBUILD_SHARED_LIBS=OFF -DBUILD_TESTS=OFF \
  -DBUILD_CLI=OFF -DBUILD_EXAMPLES=OFF -DUSE_SSH=OFF -DUSE_HTTPS=OFF -DUSE_GSSAPI=OFF \
  -DUSE_NTLMCLIENT=OFF -DUSE_SHA1=CollisionDetection -DUSE_SHA256=Builtin -DEXPERIMENTAL_SHA256=OFF \
  -DUSE_THREADS=ON -DUSE_NSEC=ON -DUSE_ICONV=OFF -DUSE_BUNDLED_ZLIB=ON -DREGEX_BACKEND=builtin
cmake --build "$work/build" --parallel "${JOBS:-4}"
# Stage first. The destination itself is not created until the build succeeds.
DESTDIR="$work/stage" cmake --install "$work/build"
image=$work/stage$prefix
python3 -I - "$image/lib/pkgconfig/libgit2.pc" <<'PY'
import sys
from pathlib import Path
p=Path(sys.argv[1]); lines=p.read_text().splitlines(); replacements={'prefix':'${pcfiledir}/../..','libdir':'${prefix}/lib','includedir':'${prefix}/include'}
for k,v in replacements.items():
    found=[i for i,l in enumerate(lines) if l.startswith(k+'=')]; assert len(found)==1,k;lines[found[0]]=k+'='+v
p.write_text('\n'.join(lines)+'\n')
PY
notices="$image/share/doc/libgit2-1.9.7";mkdir -p "$notices";cp "$pkg"/LICENSE-{MIT,APACHE} "$notices/";cp "$pkg/libgit2/"{COPYING,AUTHORS,git.git-authors} "$notices/"
# Keep all bundled third-party notices, including notices embedded in source.
cp "$crate" "$notices/libgit2-sys-0.18.8+1.9.7.crate"
(cd "$notices" && sha256sum libgit2-sys-0.18.8+1.9.7.crate > SOURCE.sha256)
mkdir "$prefix";cp -a "$image/." "$prefix/"
