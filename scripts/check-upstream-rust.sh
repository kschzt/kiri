#!/usr/bin/env bash
# CHANNEL: build Kiri and its tests with the pinned toolchain, then let them drive
# another one, without rustup's proxies choosing the tools.
set -euo pipefail
case ${1:-} in stable|beta|nightly) channel=$1 ;; *) exit 2 ;; esac
cd "$(dirname "$0")/.."
rustup toolchain install
lab=$(mktemp -d)
trap 'rm -rf -- "$lab"' EXIT
cargo test --locked --test session --test cli --no-run --target-dir "$lab/target" \
    --message-format=json-render-diagnostics > "$lab/artifacts"
bin=$(rustc +"$channel" --print sysroot)/bin
export PATH="$bin:$PATH" RUSTUP_TOOLCHAIN="$channel"
cargo -vV
rustc -vV
for suite in session cli; do
    "$(jq -r "select(.reason == \"compiler-artifact\" and .target.name == \"$suite\") | .executable" "$lab/artifacts")"
done
