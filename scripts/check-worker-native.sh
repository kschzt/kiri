#!/usr/bin/env bash
# Native acceptance for the opt-in runner worker, on ARM64 or x86-64 GNU/Linux.
# Usage: check-worker-native.sh WORKER [TOOLCHAIN_BIN]
# Self-contained: needs a Rust toolchain, GCC, binutils and dpkg; no network,
# Python or repository checkout. Install strace too: it independently counts
# the compilers that ran, and without it the result is INCOMPLETE, not a pass.
set -u
export LC_ALL=C
umask 022
worker=$(readlink -f "$1") || exit 2
[ -x "$worker" ] || { echo "not executable: $worker"; exit 2; }
sdk=${2:-$(dirname "$(rustup which rustc 2>/dev/null || command -v rustc)")}
sdk=$(cd "$sdk" && pwd -P) || exit 2
arch=$(uname -m)
work=$(mktemp -d "${TMPDIR:-/tmp}/kiri-worker-check.XXXXXX") && work=$(cd "$work" && pwd -P) || exit 2
pass=0 fail=0 skip=0
ok() { pass=$((pass + 1)); echo "PASS  $1"; }
bad() { fail=$((fail + 1)); echo "FAIL  $1"; }
check() { local n=$1; shift; if "$@"; then ok "$n"; else bad "$n"; fi; }
skipped() { skip=$((skip + 1)); echo "SKIP  $1 (no strace)"; }
trace=()
command -v strace >/dev/null && strace -qq -o /dev/null true 2>/dev/null &&
    trace=(strace -f -qq -s 65536 -e trace=execve -o)

unset RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER RUSTFLAGS CARGO_ENCODED_RUSTFLAGS CARGO_TARGET_DIR \
    KIRI_STORE_URL KIRI_ISOLATED_DEPFILE_STORE KIRI_INCREMENTAL_ROOT LD_PRELOAD LD_LIBRARY_PATH
export PATH="$sdk:/usr/bin:/bin" RUSTC="$sdk/rustc" CARGO_INCREMENTAL=0 CARGO_NET_OFFLINE=true
export CARGO_HOME="$work/cargo-home" KIRI_NATIVE_METRICS="$work/events"

echo "host     $arch $(uname -r) $(getconf GNU_LIBC_VERSION)"
echo "worker   $(sha256sum "$worker" | cut -d' ' -f1)"
echo "rust     $("$sdk/rustc" -V)"
echo "cc       $(cc --version | head -1)"
echo "work     $work"
check "worker is an ELF for this machine" \
    test "$(readelf -h "$worker" | sed -n 's/.*Machine: *//p')" = "$(readelf -h /usr/bin/env | sed -n 's/.*Machine: *//p')"

# go LABEL MODE ARGS...: one cargo command from an empty target at a fixed path.
# MODE is stock, writer or reader. Leaves $rc, LABEL.{out,err,exec,target}.
go() {
    local label=$1 mode=$2 cmd=("$sdk/cargo" "${@:3}"); shift 2
    [ "$mode" = stock ] || cmd=("$worker" --project-run "$mode" "$project/.store" -- "${cmd[@]}")
    [ ${#trace[@]} = 0 ] || cmd=("${trace[@]}" "$work/$label.exec" "${cmd[@]}")
    : >"$work/events"
    rm -rf "$project/target"
    (cd "$project" && "${cmd[@]}") >"$work/$label.out" 2>"$work/$label.err"
    rc=$?
    cp "$work/events" "$work/$label.events"
    rm -rf "$work/$label.target"
    [ ! -d "$project/target" ] || mv "$project/target" "$work/$label.target"
}
events() { grep -c "\"phase\":\"$2\"" "$work/$1.events"; }
hit() { grep '"phase":"descriptor_hit"' "$work/$1.events" | grep -q "\"crate\":\"$2\""; }
no_hit() { ! hit "$1" "$2"; }
# Successful rustc executions that name a crate and write its product.
compiles() {
    grep -E "execve\(\"$sdk/rustc\"" "$work/$1.exec" | grep -- '"--crate-name", ' |
        grep -v -- '"--crate-name", "___"' | grep -cv -- '"--emit=dep-info='
}
products() {
    (cd "$work/$1.target/debug" && find . -mindepth 2 -type f \( -name '*.rlib' -o -name '*.rmeta' -o -name '*.d' \) \
        -printf '%m %p ' -exec sha256sum {} \; | sort)
}
same() { [ -n "$(products "$1")" ] && [ "$(products "$1")" = "$(products "$2")" ]; }
tree() { (cd "$1" && find . -type f -exec sha256sum {} + | sort | sha256sum); }
answer() { # run a fresh program against the built library
    local d search=()
    # Cargo versions lay out intermediate products differently.
    while read -r d; do search+=(-L "dependency=$d"); done < <(find "$work/$1.target/debug" -name '*-*.rlib' -printf '%h\n' | sort -u)
    echo "fn main(){println!(\"{}\",$2::number())}" >"$work/probe.rs"
    "$sdk/rustc" "$work/probe.rs" -o "$work/probe" "${search[@]}" --extern "$2=$(find "$work/$1.target/debug" -name "lib$2-*.rlib")" &&
        "$work/probe"
}

# The same workspace under caller-chosen names: nothing may depend on them.
libraries() {
    local tag=$1 leaf=$2 middle=$3 top=$4 peer=$5 n
    project=$work/$tag
    mkdir -p "$project"
    mkdir -m 700 "$project/.store"
    printf '[workspace]\nresolver="2"\nmembers=["%s","%s","%s","%s"]\n' "$leaf" "$middle" "$top" "$peer" >"$project/Cargo.toml"
    for n in "$leaf:" "$middle:$leaf" "$top:$middle" "$peer:"; do
        local dep=${n#*:}; n=${n%%:*}
        mkdir -p "$project/$n/src"
        printf '[package]\nname="%s"\nversion="0.1.0"\nedition="2021"\n[dependencies]\n' "$n" >"$project/$n/Cargo.toml"
        [ -z "$dep" ] || printf '%s={path="../%s"}\n' "$dep" "$dep" >>"$project/$n/Cargo.toml"
        printf 'pub fn number()->u32{%s}\n#[test] fn fresh(){assert_eq!(number(),42)}\n' "${dep:+$dep::number()}${dep:-42}" |
            sed "s/number()$dep}/number()}/" >"$project/$n/src/lib.rs"
    done
    (cd "$project" && "$sdk/cargo" generate-lockfile) 2>/dev/null
    local b=(build -q -j2 --workspace --lib)

    go "$tag-stock" stock "${b[@]}"
    check "$tag: stock build" test $rc = 0
    go "$tag-writer" writer "${b[@]}"
    check "$tag: writer publishes all 4 libraries" test "$rc:$(events "$tag-writer" descriptor_published)" = 0:4
    check "$tag: writer products equal stock (bytes, modes)" same "$tag-stock" "$tag-writer"
    local before; before=$(tree "$project/.store")
    go "$tag-reader" reader "${b[@]}"
    check "$tag: empty target restores all 4 libraries" test "$rc:$(events "$tag-reader" descriptor_hit)" = 0:4
    check "$tag: restored products equal stock (bytes, modes)" same "$tag-stock" "$tag-reader"
    if [ ${#trace[@]} = 0 ]; then skipped "$tag: restore runs zero product rustc"; else
        check "$tag: tracer sees the writer's 4 product rustc" test "$(compiles "$tag-writer")" = 4
        check "$tag: restore runs zero product rustc" test "$(compiles "$tag-reader")" = 0
    fi
    check "$tag: restored library runs" test "$(answer "$tag-reader" "$top")" = 42

    go "$tag-harness" reader test -q -j2 --workspace --lib
    check "$tag: tests run fresh and pass" test "$rc:$(grep -c 'test result: ok. 1 passed' "$work/$tag-harness.out")" = 0:4
    RUSTFLAGS=-Ctarget-cpu=native go "$tag-cpu" reader "${b[@]}"
    check "$tag: host-dependent code generation is never restored" test "$rc:$(events "$tag-cpu" descriptor_hit)" = 0:0

    cp "$project/$leaf/src/lib.rs" "$work/leaf.rs"
    sed -i 's/{42}/{43}/' "$project/$leaf/src/lib.rs"
    go "$tag-edit" reader "${b[@]}"
    check "$tag: edited build succeeds" test $rc = 0
    check "$tag: unrelated library still restored" hit "$tag-edit" "$peer"
    for n in "$leaf" "$middle" "$top"; do
        check "$tag: changed input rebuilds $n" no_hit "$tag-edit" "$n"
    done
    check "$tag: edited library runs with the new value" test "$(answer "$tag-edit" "$top")" = 43

    echo 'pub fn number()->u32{"text"}' >"$project/$leaf/src/lib.rs"
    go "$tag-red-stock" stock build -q -j1 -p "$leaf" --lib
    local want=$rc mode
    check "$tag: broken source fails in stock Cargo" test $want != 0
    for mode in reader writer; do
        go "$tag-red-$mode" $mode build -q -j1 -p "$leaf" --lib
        check "$tag: $mode keeps the compile error status" test $rc = $want
        check "$tag: $mode keeps the compile error text" cmp -s "$work/$tag-red-stock.err" "$work/$tag-red-$mode.err"
        check "$tag: $mode publishes no failure" test "$(events "$tag-red-$mode" descriptor_published)" = 0
    done
    cp "$work/leaf.rs" "$project/$leaf/src/lib.rs"
    check "$tag: store unchanged since the first build" test "$(tree "$project/.store")" = "$before"
}

# A build script that compiles C through the same ELF, and a library above it
# that inherits `-L native`.
native() {
    project=$work/native
    mkdir -p "$project/clib/src" "$project/user/src"
    mkdir -m 700 "$project/.store" "$work/ccache"
    printf '[workspace]\nresolver="2"\nmembers=["clib","user"]\n' >"$project/Cargo.toml"
    printf '[package]\nname="clib"\nversion="0.1.0"\nedition="2021"\n' >"$project/clib/Cargo.toml"
    printf '[package]\nname="user"\nversion="0.1.0"\nedition="2021"\n[dependencies]\nclib={path="../clib"}\n' >"$project/user/Cargo.toml"
    printf '#include <stdlib.h>\n#include "value.h"\nint value(void){return abs(-VALUE);}\n' >"$project/clib/v.c"
    echo '#define VALUE 42' >"$project/clib/value.h"
    cat >"$project/clib/build.rs" <<'RS'
use std::{env::var, process::Command};
fn main() {
    let (out, tool) = (var("OUT_DIR").unwrap(), var("NATIVE_TOOL").unwrap());
    let run = |kind: &str, args: &[&str]| {
        let s = Command::new(&tool).args(["--native-tool", kind, &format!("/usr/bin/{kind}"), "--"]).args(args).status();
        assert!(s.unwrap().success());
    };
    let (o, a) = (format!("{out}/v.o"), format!("{out}/libv.a"));
    run("cc", &["-O2", "-fPIC", "-ffunction-sections", "-c", "v.c", "-o", &o]);
    run("ar", &["cqD", &a, &o]);
    run("ar", &["sD", &a]);
    println!("cargo:rerun-if-changed=.\ncargo:rustc-link-search=native={out}\ncargo:rustc-link-lib=static=v");
}
RS
    echo 'extern "C" {fn value()->i32;} pub fn number()->i32{unsafe{value()}}' >"$project/clib/src/lib.rs"
    echo 'pub fn number()->i32{clib::number()} #[test] fn fresh(){assert_eq!(number(),42)}' >"$project/user/src/lib.rs"
    (cd "$project" && "$sdk/cargo" generate-lockfile) 2>/dev/null
    export NATIVE_TOOL=$worker KIRI_NATIVE_CACHE_DIR
    local b=(build -q -j2 --workspace --lib)
    cobjects() { (cd "$work/$1.target/debug/build" && find . -type f \( -name v.o -o -name libv.a \) -printf '%m %p ' -exec sha256sum {} \; | sort); }
    tools() { grep -E 'execve\("/usr/bin/(cc|ar)"' "$work/$1.exec" | grep -cE '"-c", "v.c"|"cqD"|"sD"'; }

    KIRI_NATIVE_CACHE_DIR=; go native-stock stock "${b[@]}"
    check "native: stock build" test $rc = 0
    KIRI_NATIVE_CACHE_DIR=$work/ccache; go native-writer writer "${b[@]}"
    check "native: 3 cc/ar results published" test "$rc:$(ls "$work/ccache/entries" | wc -l)" = 0:3
    check "native: helper output equals stock" test "$(cobjects native-stock)" = "$(cobjects native-writer)"
    check "native: library above a native directory published" grep -q '"crate":"user".*descriptor_published\|descriptor_published.*"crate":"user"' "$work/native-writer.events"
    check "native: library that bundles the archive stays local" no_publish native-writer clib
    # Cargo's role variables are part of the tool environment; keep them equal.
    go native-again writer "${b[@]}"
    check "native: restored cc/ar output equals stock" test "$rc:$(cobjects native-stock)" = "0:$(cobjects native-again)"
    check "native: library above a native directory restored" hit native-again user
    if [ ${#trace[@]} = 0 ]; then skipped "native: restore runs no cc or ar product"; else
        check "native: tracer sees the writer's cc and ar" test "$(tools native-writer)" = 3
        check "native: restore runs no cc or ar product" test "$(tools native-again)" = 0
    fi
    echo '#define VALUE 41' >"$project/clib/value.h"
    go native-edit writer test -q --workspace --lib
    check "native: changed header reaches the test verdict" test "$rc:$(grep -c 'test fresh ... FAILED\|FAILED. 0 passed' "$work/native-edit.out")" = 101:1
    echo 'int broken(' >"$project/clib/v.c"
    for m in '' "$work/ccache"; do
        KIRI_NATIVE_CACHE_DIR=$m "$worker" --native-tool cc /usr/bin/cc -- -c "$project/clib/v.c" -o "$work/v.o" 2>"$work/cc.${m:+on}"
        echo "rc=$?" >>"$work/cc.${m:+on}"
    done
    check "native: C error keeps text and status" cmp -s "$work/cc." "$work/cc.on"
    check "native: C error is an error" grep -qx 'rc=1' "$work/cc."
}
no_publish() { ! grep '"phase":"descriptor_published"' "$work/$1.events" | grep -q "\"crate\":\"$2\""; }

libraries original leaf middle consumer peer
libraries renamed quokka_a zeta9 core_utils_x mnemonic
native

echo
echo "$arch: $pass passed, $fail failed, $skip skipped"
if [ $fail != 0 ]; then
    echo "Reasons the worker gave for compiling locally:"
    grep -ho '"reason":"[^"]*"' "$work"/*.events | sort | uniq -c
    echo "RESULT: FAIL (evidence kept in $work)"
    exit 1
fi
rm -rf "$work"
if [ $skip != 0 ]; then echo "RESULT: INCOMPLETE"; exit 3; fi
echo "RESULT: PASS"
