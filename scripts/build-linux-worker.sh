#!/bin/sh
# Cross-build the opt-in runner worker as one ELF with a low glibc floor.
# Usage: scripts/build-linux-worker.sh [aarch64|x86_64] [GLIBC]
# Needs cargo-zigbuild, zig and the Rust target for the active toolchain:
#   cargo install --locked cargo-zigbuild
#   rustup target add aarch64-unknown-linux-gnu
set -eu
cd "$(dirname "$0")/.."
root=$(pwd -P)
triple=${1:-aarch64}-unknown-linux-gnu
glibc=${2:-2.17}
target=${CARGO_TARGET_DIR:-$root/target}
# Keep the builder's own paths out of the binary.
CARGO_ENCODED_RUSTFLAGS=$(printf '%s\037' \
    "--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo" \
    "--remap-path-prefix=$target=/target")--remap-path-prefix=$root=/kiri
export CARGO_ENCODED_RUSTFLAGS CARGO_TARGET_DIR="$target"
cargo zigbuild --locked --release --features runner-worker \
    --bin kiri-build-worker --target "$triple.$glibc"
bin=$target/$triple/release/kiri-build-worker
# The dynamic symbol versions are the actual floor.
max=$(LC_ALL=C tr -c 'A-Z0-9_.' '\n' <"$bin" | sed -n 's/^GLIBC_\([0-9][0-9.]*\)$/\1/p' |
    sort -t. -k1,1n -k2,2n -k3,3n | tail -1)
rustc --version
printf '%s\n' "$bin" "glibc max: $max"
if command -v sha256sum >/dev/null; then sha256sum "$bin"; else shasum -a 256 "$bin"; fi
