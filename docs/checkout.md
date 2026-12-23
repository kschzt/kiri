# Private disk targets for a trusted checkout

Use the default binary, an unprivileged user, a preinstalled native Cargo/Rust toolchain on PATH and a new, dedicated, private local directory outside the checkout. Use an absolute canonical path (no symlinks), mode 0700, on a machine and filesystem you trust. Do not share, sync or seed this directory. Do not use a runner cache or a directory from another user.

```sh
mkdir -m 700 "$HOME/kiri-private"
cargo kiri local "$HOME/kiri-private" build --release
cargo kiri local "$HOME/kiri-private" check
cargo kiri local "$HOME/kiri-private" test --verbose
```

Supported options: `--workspace`, `--all-targets`, `--lib`, `--bins`, `--tests`, `--all-features`, `--no-default-features`, `--release`, `--verbose`, `--message-format=json`. Cargo validates combinations. No configuration, wrapper or target-directory arguments. No implicit local mode on missing or broken policy, a remote miss or failed authentication. The runner policy directory, a proof role or an offline-proof binary prevents this mode, even when requested explicitly.

When Kiri refuses a request, it prints one `kiri:` line saying what to change and exits with status 1 before running a build. Otherwise you get Cargo's own output and exit status. `local` does not use `KIRI_STORE_URL`; if it is set, Kiri says so once.

## Why did my second build recompile?

Run the **same request** again with `--verbose`. Read Kiri's target selection first, then Cargo's output for the crate you care about:

| What you see | What it tells you |
| --- | --- |
| `local cold` | Kiri selected a new target directory. In default local mode, even a Rust source edit can select a different directory. |
| `local retained` and Cargo `Compiling` | The directory survived, but Cargo decided this crate needed rebuilding. Retaining a target is not a cache hit for every crate in it. |
| `local retained` and Cargo `Fresh` | Cargo reused this crate's compiler output. If you requested tests, they still run and can fail. |
| `local uncached reason=…` | Kiri chose a fresh target for this invocation. See [Reading an uncached reason](#reading-an-uncached-reason). |

On a retained `test --verbose` request, Kiri prints `Reusing the target directory, not a test result.` A test that reads a changed file at runtime can therefore fail even when Cargo reports `Fresh`.

If the build is slow despite `Fresh`, check whether the time is spent **running tests**, not compiling them. For the distinction between an empty target and a warm one in measured workloads, see the [results](results.md).

## What if I build the same checkout in another directory?

Expect a **safe miss**, not reuse across checkouts. Even with identical sources, a lockfile and the same private Kiri directory, a different canonical checkout path selects a different keyed target. In a native Apple Silicon macOS trial (Rust/Cargo 1.100.1), a dependency-free binary built `cold` and then `retained` with Cargo `Fresh` **in each location**, in both default `local` and `local --cargo-owned` mode. `retained` meant that location's own target, not a result imported from the first checkout.

The path can affect the program itself. After changing the binary in both copies to print `env!("CARGO_MANIFEST_DIR")`, we ran each binary and compared its output to plain Cargo built with an empty target in the same checkout. Both Kiri modes printed the correct local directory in each copy. Default `local` reported `uncached reason=external-input-marker` and compiled on every request. `--cargo-owned` retained each checkout's target, but Cargo recompiled the edit and reported `Fresh` only on the unchanged repeat.

The [configured Linux ARM64 runner](architecture.md) is a different workflow: it exposes the selected snapshot at `/src` and the target at `/target` inside the sandbox. These logical paths do not make a native target portable. This Mac trial did not test a configured shared-cache hit, byte-identical binaries, or two-location behavior on Linux or Windows.

## What gets reused

* `local cold` creates a private target directory. `local retained` selects an existing directory, **not** a successful action. Cargo still checks its fingerprints and toolchain, decides whether to recompile and executes tests. Look for Cargo's `Fresh` with `--verbose`. There is no serialized success verdict, manifest upload, CAS export or independent reader.
* The initial partition is for one dependency-free package at the workspace root with ordinary library/binary targets under `src/`. The key hashes the canonical checkout path, Cargo and rustc version reports, current Cargo.toml, Cargo.lock and sorted names and bytes of ordinary Rust sources under `src/`. No Git index, commit, file timestamp, archive or environment dump. New and dirty Rust files count. Cargo can create/update Cargo.lock as in a normal build. A change selects a different target tree, even if its mtime was restored. This trades disk for conservative invalidation; edits don't share intermediate units. Remove unused private targets only when idle.
* `local uncached` runs the requested offline Cargo operation with a fresh target. A package with any dependency, or a workspace with more than one member, is uncached, so default mode compiles it from scratch every time; use [`--cargo-owned`](#opt-in-to-cargo-owned-workspace-targets) where it is supported, or plain Cargo. Other examples include build scripts, proc macros, non-Rust source assets, links, large files and possible external input markers. The marker filter is conservative, not a Rust parser or proof of hermeticity. Cargo remains authoritative even if a marker isn't recognized. Successful builds retain the reported directory for the user; uncached tests/checks and failed uncached builds discard it. Nothing selects that directory for reuse. Dependencies must already be available offline. Unsupported options, unsafe caches, discovered Cargo config files and compiler overrides are refused rather than retried under different trust settings.

## Reclaim one target or recover from a partial build

For `cargo kiri local` only, the unit to discard is **one complete target directory**, not individual Cargo fingerprints, lock files or compiler outputs. Use this procedure to free space or when you no longer trust the contents of a target after an interruption:

1. Stop jobs that could start another build. Wait for Kiri, Cargo and their children (including compilers, build scripts and tests) to exit. If you cannot establish that the target is idle, leave it alone. A `target=` line identifies a directory; it doesn't show that the writer has finished.
2. Locate the exact `target=` path from the run's Kiri status line. Check that it is a real directory, not a link, directly inside the dedicated private directory you passed to `local`. Save any final binaries you still need, then delete **only that child directory**. Don't guess from a timestamp, use a wildcard, or delete the parent, checkout or Cargo home: dependencies may be needed offline. If you can't identify the child, use a new empty private directory for recovery and defer cleanup.
3. Rerun the original command. With unchanged inputs a previously keyed target should now report `cold`, not `retained`; an uncached request gets another fresh directory. Check Cargo's exit status and, for tests, the actual test verdict. `retained` alone never verifies a partially written artifact.

The [checkout test](../tests/checkout.rs) truncates a Cargo-reported library **after** a synthetic build exits, discards just that target, then checks that a cold build produces a nonempty library and the named test passes. This tests recovery by rebuilding, not atomic writes, live eviction or automatic repair after a crash. It does not apply to a configured shared cache.

## Opt in to Cargo-owned workspace targets

This mode accepts only Rust and Cargo **1.100.1** on ARM64 GNU Linux, Apple Silicon macOS or Windows x64 MSVC. It refuses x86-64 Linux and other Rust releases. From the trusted workspace root, with that native toolchain's real `bin` directory (not rustup's proxies) first on PATH:

```sh
cargo kiri local --cargo-owned "$HOME/kiri-private" test --workspace --verbose
```

This is a different contract, never an automatic fallback. `KIRI local cargo-owned retained` means only that this checkout's directory already exists. Every request runs Cargo with `--locked --offline`. Cargo owns source freshness, build-script rerun rules, native inputs and test execution. Changing a source normally reuses the directory and rebuilds affected units. Backdating a file or omitting a script input can give stale results just as with ordinary Cargo; **do not use this mode if same-mtime correctness or independently verified artifacts are required**. The default `local` rules above are unchanged.

* Admission uses locked offline Cargo metadata filtered to the native host. Use an existing regular lockfile, workspace-local canonical path packages and/or crates.io packages already available in Cargo home. Git, alternate registries and external path packages in the resolved graph are refused. Cargo-owned mode additionally accepts one `-p NAME` or `--package NAME` (an unambiguous workspace member, not combined with `--workspace`). For `test`, `--test NAME` selects one integration target instead of `--lib`, `--bins`, `--tests` or `--all-targets`. Use `-p ignore --lib` for just the selected library. Names must be separate arguments of 1–64 ASCII letters, digits, underscores or hyphens, not starting with a hyphen. No globs, package ID specs, arbitrary Cargo flags or harness arguments.
* Without `--target`, the optional root `.cargo/config.toml` must be a regular, single-link file (at most 64 KiB) in a real `.cargo` directory. Only nonempty `target` tables are admitted. A literal selector must exactly match a built-in from the validated rustc's `--print target-list` and differ from both the host and the effective build target. Here those are the same: no `--target`, `build.target` or environment target selection. Such a table may contain `runner` (a nonblank command string or string array with a nonempty program) and/or `rustflags` (string or string array). The pre-existing exact `cfg(all(target_os = "windows", target_env = "msvc"))` exception still accepts only string-array `rustflags` on this native host; Kiri does not evaluate arbitrary cfg expressions. Cargo reads the original bytes; Kiri never removes or rewrites a setting.
* Any active, unknown or mixed unsupported setting refuses the whole invocation before workspace metadata or build/test execution. No include, alias, linker, wrapper, `[env]`, source replacement or build directory overrides. Legacy, ancestor and Cargo-home config remain unsupported. The environment filter still refuses nonempty compiler overrides and `CARGO_*` settings except `CARGO_HOME` and `CARGO_NET_OFFLINE=true`.
* The separate directory key includes checkout path/device/inode, content of admitted config, workspace/path manifests and lockfile, toolchain bin path, Cargo/rustc version reports and cargo/rustc/rustdoc executable digests. This is **not** a digest of a complete SDK, linker, libraries, script inputs or compiled outputs. Use a stable trusted host installation; discard the private targets after changing native tools/libraries or replacing the checkout. Never copy or share these directories. There is no SDK or RE handoff.

### Trial: build for a different built-in target

On an already admitted Cargo-owned host, first establish that plain Cargo can build the trusted project for the chosen target. Supply the target Rust standard library, C compiler/linker, headers and libraries yourself. Kiri does not install or select them. Keep the direct pinned **host** toolchain bin first on PATH; put the target tools on that same trusted PATH. From the workspace root:

```sh
cargo kiri local --cargo-owned "$HOME/kiri-private" build --target "$triple"
```

Only an explicit `build` in this mode takes `--target` (not on a Windows host), once, as a separate literal name from the pinned rustc's built-in target list. No custom target files. For this invocation the optional root config may contain **only** `[target.<selected-triple>]` with `linker`, `runner`, or both. The linker must be a preinstalled driver basename: `gcc`, `clang` or a toolchain-prefixed name ending in `-gcc` or `-clang` (for example `x86_64-w64-mingw32-gcc`). The runner declaration may name one program (`name` or `./name`, as a string or singleton string array), not a command line. This table matches the selected target; it is **not inactive**. Cargo's `build` does not launch a target runner, and Kiri does not resolve or dispatch it. This does not admit `run` or `test --target`. No rustflags, host overrides or new environment passthrough. In particular, native mode's inactive rustflags exceptions do not apply here.

For this trial the locked offline metadata check includes **all platforms**, so it can reject a project that plain Cargo accepts; the admission check does not omit host build dependencies or target-only packages. The selected triple partitions the private directory in addition to the normal identity. Cargo builds and runs `build.rs` on the host; the script must select target C tools and declare C inputs to Cargo. The target binary is an output, not something Kiri runs. A retained directory is not a cache-hit verdict. Discard it after changing the BYO toolchain or SDK. No shared cache, remote execution, target test execution, SDK distribution or general platform qualification is implied.

The two-job rehearsal is `.github/workflows/byo-cross.yml`. On hosted Ubuntu ARM64 it compares an unwrapped Cargo build with `cargo kiri local` on a Rust CLI that calls a target-compiled C function. It requires the same private target on the unchanged repeat and after the C edit. A separate `wasm32-wasip1` build in the Linux job checks the module magic and byte equality against clean Cargo, requires a fresh repeat, and checks that the fixture runner never launched although its host build script did. No WASI module is uploaded or executed. The Windows job has no checkout: it verifies the Linux manifest digest and each executable before requiring `answer=41` from the original pair and `answer=42` from the edited pair. Both jobs must pass for evidence about this one toolchain; Linux build success or different file hashes alone are insufficient.

## Reading an uncached reason

For example, add a `build.rs` containing `fn main() {}` to an otherwise eligible dependency-free crate and run `cargo kiri local "$HOME/kiri-private" check`. Expect `KIRI local uncached reason=build-script`: Cargo discovered a build-script target, whose inputs Kiri doesn't try to predict. Even an empty build script selects a fresh target on every invocation. Keep the script if the package needs it; this message explains reuse, not a build failure.

The reason is one fixed category, not an inventory of files or environment values. `nonstandard-source`, for example, can mean a non-Rust asset under `src/`; `metadata-unavailable` means Cargo's metadata probe failed, while `identity-unavailable` covers unclassified probe errors. Read the following Cargo diagnostics for the result of the requested operation.

## Stop using local mode

Run `cargo` directly. Local mode writes no Kiri configuration to your project and leaves its `target/` alone. Once no build is using it, you can delete the private directory. `cargo uninstall cargo-kiri` removes the installed commands.

## Boundary

This is ordinary **host execution**, not a sandbox. Use trusted code, tooling and a stable checkout only. Kiri passes only PATH, HOME, CARGO_HOME, RUSTUP_HOME and RUSTUP_TOOLCHAIN from the host. It doesn't inventory `.git`, `.env` or credential directories. Cargo and programs it runs can still read host files, use the network or embed data into artifacts; `--offline` controls Cargo resolution, not arbitrary programs. Keep secrets out of sources, manifests, paths and build inputs. Kiri does not verify locally retained artifacts against an independent authority. Never import these results into a trusted or shared store. The separate SDK recipe does not acquire or authenticate upstream tools, mount a sandbox or supply project dependencies here.

## Qualification

In a clean unconfigured user environment with no runner policy, run from the package directory:

```sh
cargo test --locked --offline --test checkout -- --ignored --nocapture
```

Require one passing test. It exercises independent CLI invocations, actual Cargo freshness, fresh test failure despite unchanged sources, a same-mtime edit, deletion, uncached build-script failure, environment filtering, role refusal and cache ownership boundary checks. It is not a benchmark.

On the pinned native GNU ARM64 gate, also run all three oracles with the direct toolchain on PATH:

```sh
export PATH="$(rustc --print sysroot)/bin:$PATH"
cargo test --locked --offline --test checkout_oracle -- --ignored --nocapture
```

Require three passing tests, not a filtered or skipped result. The input oracle protects the default input and same-mtime controls. The workspace oracle compares the opt-in workspace against a new plain Cargo target, checks an inactive runner leaves no witness and shows that moving the same runner to the host table makes Kiri refuse it while plain Cargo executes it. The native archive oracle edits only a C source and then restores it. Its linked test must pass, fail and pass again on the retained Cargo-owned target and on an empty plain Cargo target for each phase.

### BLAKE3 Linux acceptance (not a shared-cache test)

Use a disposable native ARM64 GNU checkout of BLAKE3 1.8.9 at `3d2992d47ca48a023da9f20dd458d1dadc3ab895`, one generated lockfile shared by all arms (record its SHA-256), and its prefetched crates. Use Rust/Cargo 1.100.1, GCC 13.3.0, GNU ld 2.42, default features, direct toolchain bin first on PATH and an unconfigured Cargo home. Run without network. **Leave `.cargo/config.toml` tracked and byte-identical** throughout; do not install a substitute runner or disable NEON.

For each of parent, edit and revert, from that same workspace root run all three commands below. Set `PLAIN` and `PRIVATE` to separate initially empty canonical directories outside the checkout (`PRIVATE` mode 0700); keep both across phases. Save exit codes, verbose stderr and sorted named libtest verdicts separately for each run. `mktemp -d` must also allocate outside the checkout.

```sh
cargo test --locked --offline --target-dir "$(mktemp -d)" -p blake3 --lib --verbose
cargo test --locked --offline --target-dir "$PLAIN" -p blake3 --lib --verbose
cargo-kiri kiri local --cargo-owned "$PRIVATE" test -p blake3 --lib --verbose
```

1. Parent: all 41 pass, exit 0. Confirm the build script compiled `c/blake3_neon.c` and the archive defines `blake3_hash_many_neon`.
2. Edit **only** the two rotation shift counts in `rot7_128` in `c/blake3_neon.c`, 7/25 → 6/26, with a normal forward mtime. Require 36 pass and exactly five named failures, exit 101: `hazmat::test::test_grouped_hash`, `neon::test::test_hash_many`, `test::test_compare_update_multiple`, `test::test_compare_reference_impl`, `test::test_update_reader`.
3. Restore only `c/blake3_neon.c` from the pin, again with a fresh mtime. Require the original 41 passes, exit 0. All three named verdict sets must match within each phase; Kiri must report cold, retained, retained on the same target. Reject a skipped test, compile failure, changed config or stale green. This qualifies Cargo-owned local behavior only.
