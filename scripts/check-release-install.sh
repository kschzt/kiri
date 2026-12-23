#!/bin/sh
# Downstream, default-feature install acceptance.
set -eu
umask 077
export PATH=/usr/bin:/bin LC_ALL=C
unset CDPATH

die() { printf 'check-release-install: %s\n' "$*" >&2; exit 1; }
[ "$#" -eq 0 ] || die 'expected no arguments'
[ "$(uname -s)" = Linux ] && [ "$(id -u)" != 0 ] || die 'requires unprivileged Linux'
repo=$(cd "$(dirname "$0")/.." && pwd -P)
cd "$repo"
status=$(git status --porcelain --untracked-files=all)
[ -z "$status" ] || die 'requires a clean release checkout'
case ${RUST_BIN:-} in /*) ;; *) die 'set RUST_BIN to an absolute native toolchain bin directory';; esac
seed=${CARGO_HOME:-$HOME/.cargo}/registry
[ -d "$seed/index" ] && [ -d "$seed/cache" ] || die 'requires a pre-fetched Cargo registry'

work=$(mktemp -d /tmp/kiri-release-install.XXXXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' HUP INT TERM
mkdir "$work/tools" "$work/home" "$work/tmp" "$work/cargo" "$work/cargo/registry" \
    "$work/archive" "$work/project" "$work/project/src" "$work/cache" "$work/consumer-home"
for tool in cargo rustc rustdoc; do
    exe=$(realpath -e "$RUST_BIN/$tool")
    case $exe in "$repo"/*|*/rustup) die "requires real host $tool outside the checkout";; esac
    [ -x "$exe" ] || die "not executable: $exe"
    ln -s "$exe" "$work/tools/$tool"
done
# Never inherit the seed's Cargo config, programs, unpacked sources or credentials.
cp -R -- "$seed/index" "$seed/cache" "$work/cargo/registry/"
binpath=$work/tools:/usr/bin:/bin
isolated() {
    env -i HOME="$work/home" TMPDIR="$work/tmp" PATH="$binpath" LC_ALL=C \
        CARGO_HOME="$cargo_home" CARGO_NET_OFFLINE=true "$@"
}
cargo_home=$work/cargo
isolated rustc -Vv
isolated cargo -V
isolated cargo package --locked --offline --no-verify --target-dir "$work/package-target"
set -- "$work"/package-target/package/*.crate
[ "$#" -eq 1 ] && [ -f "$1" ] || die 'expected exactly one package archive'
tar -xzf "$1" -C "$work/archive"
source_dir=$work/archive/$(basename "$1" .crate)
[ -s "$source_dir/Cargo.lock" ] || die 'package is missing Cargo.lock'
cd "$work"
isolated cargo install --locked --offline --path "$source_dir" --root "$work/install" \
    --target-dir "$work/install-target"

binpath=$work/install/bin:$binpath
cargo_home=$work/consumer-home
cd "$work/project"
[ "$(isolated sh -c 'command -v cargo-kiri')" = "$work/install/bin/cargo-kiri" ] || die 'wrong cargo-kiri'
printf '%s\n' '[package]' 'name = "installprobe"' 'version = "0.1.0"' 'edition = "2021"' > Cargo.toml
cat > src/lib.rs <<'RUST'
#[test]
fn runtime_input() {
    assert_eq!(std::fs::read_to_string("input").unwrap(), "pass");
}
RUST
probe() {
    mode=$1 expected=$2 verdict=$3
    rc=0
    isolated cargo kiri local "$work/cache" test --lib --verbose > "$work/probe.log" 2>&1 || rc=$?
    cat "$work/probe.log"
    [ "$rc" = "$expected" ] || die "expected status $expected, got $rc"
    grep -q "^KIRI local $mode target=" "$work/probe.log" || die "expected $mode target"
    if [ "$mode" = retained ]; then
        grep -Eq '^[[:space:]]*Fresh installprobe v' "$work/probe.log" || die 'expected Cargo freshness'
    fi
    grep -Fxq "test runtime_input ... $verdict" "$work/probe.log" || die "missing selected case: $verdict"
}
printf pass > input
probe cold 0 ok
printf fail > input
probe retained 101 FAILED
printf pass > input
probe retained 0 ok
printf '%s\n' 'release install accepted: cold pass, retained fresh failure, retained fresh recovery'
