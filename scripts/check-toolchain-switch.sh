#!/bin/sh
# KIRI OLD_BIN NEW_BIN: a result is only restored for the compiler that made it, by command and
# for the whole request.
set -eu
kiri=$1
old=$2
new=$3
lab=$(mktemp -d)
trap 'rm -rf -- "$lab"' EXIT
mkdir -p "$lab/project/src" "$lab/bin" "$lab/made"
cd "$lab/project"
printf '%s\n' '[package]' 'name = "switchprobe"' 'version = "0.1.0"' 'edition = "2021"' > Cargo.toml
printf '%s\n' 'pub fn f() {}' > src/lib.rs
# Both compilers have the same path, and Cargo stays the same. CI waits for uploads.
ln -s "$old/cargo" "$lab/bin/cargo"
export PATH="$lab/bin:/usr/bin:/bin" CARGO_TARGET_DIR="$lab/target" CARGO_INCREMENTAL=0 CI=true
export KIRI_STORE_URL="file://$lab/store" KIRI_NATIVE_METRICS="$lab/events"
unset RUSTC_WRAPPER
# Else the first build writes it, and is not stored as a whole.
ln -s "$old/rustc" "$lab/bin/rustc"
cargo generate-lockfile
# BIN EVENT: build with that compiler. The library must be what this compiler made at first.
probe() {
    ln -sf "$1/rustc" "$lab/bin/rustc"
    rustc -V
    rm -rf "$lab/target" "$lab/events"
    case $2 in
        # With something in the folder nobody asks for the whole request.
        library_*) mkdir -p "$lab/target/other" ;;
    esac
    "$kiri" build
    grep -Fq "\"phase\":\"$2\"" "$lab/events" || { cat "$lab/events"; exit 1; }
    made=$lab/made/$(rustc -V | tr ' ' -)
    [ -e "$made" ] || cp "$lab/target/debug/libswitchprobe.rlib" "$made"
    cmp "$lab/target/debug/libswitchprobe.rlib" "$made"
}
for what in library whole; do
    probe "$old" "${what}_published"
    probe "$old" "${what}_hit"
    probe "$new" "${what}_published"
    probe "$new" "${what}_hit"
    probe "$old" "${what}_hit"
done
# Otherwise the comparison above proves nothing.
set -- "$lab"/made/*
[ $# = 2 ] && ! cmp -s "$1" "$2"
