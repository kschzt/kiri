#!/bin/sh
# Same checkout, Kiri executable, Cargo and private store. Change the target
# namespace first, then switch only rustc and roll back.
set -eu
kiri=$1
old=$2
new=$3
lab=$(mktemp -d)
trap 'rm -rf -- "$lab"' EXIT
lab=$(cd "$lab" && pwd -P)
mkdir "$lab/project" "$lab/project/src" "$lab/bin" "$lab/home"
ln -s "$old/cargo" "$lab/bin/cargo"
cd "$lab/project"
printf '%s\n' '[package]' 'name = "switchprobe"' 'version = "0.1.0"' 'edition = "2021"' > Cargo.toml
printf '%s\n' 'fn main() {}' > src/main.rs
export CARGO_HOME="$lab/home"
probe() {
    ln -sf "$1/rustc" "$lab/bin/rustc"
    export PATH="$lab/bin:/usr/bin:/bin"
    cargo -V
    rustc -V
    "$kiri" local "$lab/cache" build --verbose > "$lab/log" 2>&1 || { cat "$lab/log"; exit 1; }
    grep -F "KIRI local $2 target=" "$lab/log"
    grep -F "$3 switchprobe" "$lab/log"
}
probe "$old" cold Compiling
# Model a populated, idle target from the retired host-v1 namespace. Keep
# even the current key suffix: the namespace alone must prevent adoption.
set -- "$lab/cache"/host-v2-*
[ "$#" -eq 1 ] && [ -d "$1" ] || exit 1
legacy="$lab/cache/host-v1-${1##*/host-v2-}"
mv "$1" "$legacy"
printf '%s\n' legacy > "$legacy/namespace-witness"
probe "$old" cold Compiling
[ -x "$1/debug/switchprobe" ] && [ ! -e "$1/namespace-witness" ] || exit 1
probe "$old" retained Fresh
probe "$new" cold Compiling
probe "$new" retained Fresh
probe "$old" retained Fresh
[ -x "$legacy/debug/switchprobe" ] && grep -Fxq legacy "$legacy/namespace-witness" || exit 1
