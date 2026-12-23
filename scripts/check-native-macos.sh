#!/usr/bin/env bash
# Run only on a hosted macos-15 arm64 runner, with the locked registry prefetched.
set -euo pipefail
umask 077
[[ $(uname -sm) == 'Darwin arm64' && $RUNNER_ENVIRONMENT == github-hosted ]]
bin=$(rustc --print sysroot)/bin
export PATH="$bin:$PATH"
work=$(mktemp -d "/private/tmp/native kiri.XXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir -p "$work"/{archive,cache,home,consumer,crate/src}
cargo package --locked --offline --no-verify --target-dir "$work/pkg"
archives=("$work/pkg/package/"*.crate)
[[ ${#archives[@]} == 1 ]]
tar -xf "${archives[0]}" -C "$work/archive"
(cd "$work" && cargo install --locked --offline --path "$work/archive/$(basename "${archives[0]}" .crate)" --root "$work/install")
bash scripts/check-macos-member-edit.sh "$work/install/bin"
cd "$work/crate"
run() { env -i HOME="$work/home" CARGO_HOME="$work/consumer" PATH="$bin:$work/install/bin:/usr/bin:/bin" "$@"; }
printf '%s\n' '[package]' 'name="probe"' 'version="0.1.0"' 'edition="2021"' > Cargo.toml
cat > src/lib.rs <<'RS'
#[test]
fn runtime_input() { assert_eq!(std::fs::read_to_string("input").unwrap(), "pass"); }
RS
probe() {
  local label=$1 rc=$2 verdict=$3 compile=$4 status=0
  run cargo kiri local "${opts[@]}" "$work/cache" test --lib --verbose >"$work/log" 2>&1 || status=$?
  cat "$work/log"
  [[ $status == "$rc" ]]
  grep -Fq "KIRI local $label target=" "$work/log"
  grep -Fxq "test runtime_input ... $verdict" "$work/log"
  if [[ $compile == no ]]; then
    grep -Eq '^[[:space:]]*Fresh probe v' "$work/log"
    if grep -Eq '^[[:space:]]*Compiling ' "$work/log"; then return 1; fi
  else
    grep -Eq '^[[:space:]]*Compiling probe v' "$work/log"
  fi
}
opts=()
# Bash 3.2 treats empty-array expansion as unbound under nounset.
set +u
printf pass > input
probe cold 0 ok yes
printf fail > input
probe retained 101 FAILED no
printf pass > input
probe retained 0 ok no
# Make this a real workspace: default eligibility must no longer select host-v2.
printf '\n[workspace]\nmembers=["member"]\n' >> Cargo.toml
mkdir -p member/src
printf '%s\n' '[package]' 'name="member"' 'version="0.1.0"' 'edition="2021"' > member/Cargo.toml
printf 'pub fn value() {}\n' > member/src/lib.rs
run cargo generate-lockfile --offline
opts=(--cargo-owned)
probe 'cargo-owned cold' 0 ok yes
printf fail > input
probe 'cargo-owned retained' 101 FAILED no
printf pass > input
probe 'cargo-owned retained' 0 ok no
printf '\n#[test] fn edited() {}\n' >> src/lib.rs
probe 'cargo-owned retained' 0 ok yes
grep -Fxq 'test edited ... ok' "$work/log"
reject() {
  local status=0
  run "$@" >"$work/refusal" 2>&1 || status=$?
  [[ $status == 1 ]] && ! grep -q '^KIRI local .*target=' "$work/refusal" || { cat "$work/refusal"; return 1; }
}
cp -R "$work/crate" "$work/other workspace"
(cd "$work/other workspace" && probe 'cargo-owned cold' 0 ok yes)
mkdir -m 700 inside
reject cargo kiri local --cargo-owned "$PWD/inside" test
ln -s "$work/cache" "$work/link"
reject cargo kiri local "$work/link" test
chmod 755 "$work/cache"
reject cargo kiri local "$work/cache" test
chmod 700 "$work/cache"
chmod +a "everyone allow list" "$work/cache"
reject cargo kiri local "$work/cache" test
chmod -N "$work/cache"
reject env RUSTC_WRAPPER=/bin/false cargo kiri local --cargo-owned "$work/cache" test
mkdir .cargo
printf '[build]\ntarget-dir="inside"\n' > .cargo/config.toml
reject cargo kiri local --cargo-owned "$work/cache" test
