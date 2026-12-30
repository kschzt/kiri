#!/usr/bin/env bash
# Package Kiri, install the package as a user would, and use it on a new project.
# With a folder that has `kiri` and `cargo-kiri`, such as an unpacked release, use those instead.
set -euo pipefail
ready=${1:+$(cd "$1" && pwd)}
cd "$(dirname "$0")/.."
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
# A clean machine: nothing of this repository's settings, and an empty Cargo home.
toolchain=$(rustc --print sysroot)
unset CARGO_TARGET_DIR CARGO_INCREMENTAL RUSTC_WRAPPER CI
if [ -z "$ready" ]; then
    cargo package --locked --no-verify --target-dir "$work/package"
    tar -xzf "$work"/package/package/cargo-kiri-*.crate -C "$work"
    cargo install --locked --path "$work"/cargo-kiri-*/ --root "$work/install"
    ready=$work/install/bin
fi
export CARGO_HOME="$work/home" RUSTUP_TOOLCHAIN="$toolchain" PATH="$ready:$PATH"

mkdir -p "$work/probe/src"
cd "$work/probe"
printf '[package]\nname = "probe"\nversion = "0.1.0"\nedition = "2021"\n' > Cargo.toml
cat > src/lib.rs <<'RUST'
#[test]
fn runtime_input() {
    assert_eq!(std::fs::read_to_string("input").unwrap(), "pass");
}
RUST
# INPUT STATUS VERDICT ACTION: every test run is a new one, whatever was compiled.
probe() {
    printf %s "$1" > input
    for kiri in "kiri" "cargo kiri"; do
        status=0
        $kiri test --lib --verbose > log 2>&1 || status=$?
        cat log
        [ "$status" = "$2" ]
        grep -q "^test runtime_input \.\.\. $3" log
        grep -Eq "^ *$4 probe v" log
        set -- "$1" "$2" "$3" Fresh
    done
}
probe pass 0 ok Compiling
probe fail 101 FAILED Fresh
probe pass 0 ok Fresh
echo '// edited' >> src/lib.rs
probe pass 0 ok 'Compiling|^ *Dirty'
echo "install accepted"
