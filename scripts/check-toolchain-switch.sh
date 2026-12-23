#!/bin/sh
# KIRI OLD_BIN NEW_BIN: a result is only restored for the compiler that made it.
set -eu
kiri=$1
old=$2
new=$3
lab=$(mktemp -d)
trap 'rm -rf -- "$lab"' EXIT
mkdir -p "$lab/project/src" "$lab/bin"
cd "$lab/project"
printf '%s\n' '[package]' 'name = "switchprobe"' 'version = "0.1.0"' 'edition = "2021"' > Cargo.toml
printf '%s\n' 'pub fn f() {}' > src/lib.rs
# Both compilers have the same path, and Cargo stays the same. CI waits for uploads.
ln -s "$old/cargo" "$lab/bin/cargo"
export PATH="$lab/bin:/usr/bin:/bin" CARGO_TARGET_DIR="$lab/target" CARGO_INCREMENTAL=0 CI=true
export KIRI_STORE_URL="file://$lab/store" KIRI_NATIVE_METRICS="$lab/events"
unset RUSTC_WRAPPER
probe() {
    ln -sf "$1/rustc" "$lab/bin/rustc"
    rustc -V
    rm -rf "$lab/target" "$lab/events"
    "$kiri" build
    grep -Fq "\"phase\":\"$2\"" "$lab/events" || { cat "$lab/events"; exit 1; }
}
probe "$old" library_published
probe "$old" library_hit
probe "$new" library_published
probe "$new" library_hit
probe "$old" library_hit
