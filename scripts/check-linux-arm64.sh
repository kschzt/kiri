#!/bin/sh
# Ordinary offline checks.
set -eu

die() { printf 'check-linux-arm64: %s\n' "$*" >&2; exit 1; }
[ "$#" -eq 0 ] || die 'expected no arguments; both feature modes are required'
[ "$(uname -s)/$(uname -m)" = Linux/aarch64 ] || die 'requires native Linux ARM64'
[ "$(id -u)" != 0 ] || die 'run as a non-root user'
case ${RUST_BIN:-} in
    /*) ;;
    *) die 'set RUST_BIN to the absolute bin directory of the pinned Rust toolchain' ;;
esac
for tool in cargo rustc rustdoc cargo-fmt rustfmt cargo-clippy clippy-driver; do
    [ -x "$RUST_BIN/$tool" ] || die "missing executable: $RUST_BIN/$tool"
done
export PATH="$RUST_BIN:/usr/bin:/bin" RUSTC="$RUST_BIN/rustc" RUSTDOC="$RUST_BIN/rustdoc"
export RUSTFMT="$RUST_BIN/rustfmt" CARGO_NET_OFFLINE=true
cd "$(dirname "$0")/.."

release=$(python3 -I -c 'import tomllib; print(tomllib.load(open("rust-toolchain.toml", "rb"))["toolchain"]["channel"])')
host=aarch64-unknown-linux-gnu
info=$(rustc -vV)
printf '%s\n' "$info"
printf '%s\n' "$info" | grep -Fxq "release: $release" || die "expected rustc $release"
printf '%s\n' "$info" | grep -Fxq "host: $host" || die "expected rustc host $host"
case $(cargo --version) in "cargo ${release%.*}."*) ;; *) die "expected Cargo from the Rust $release series" ;; esac
cargo fmt --version
cargo clippy --version

# Check Cargo targets and their modules, not the .rs files embedded as fixture bytes.
cargo fmt --all --check
check_mode() {
    printf '\n== %s: strict Clippy and non-ignored tests ==\n' "$1"
    shift
    cargo clippy --locked --offline --all-targets --target "$host" "$@" -- -D warnings
    cargo test   --locked --offline --all-targets --target "$host" "$@"
}
check_mode default
check_mode remote-execution --features remote-execution
