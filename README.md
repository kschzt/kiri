# Kiri

Kiri lets you reuse Rust build outputs across machines through the [Remote Execution API (REAPI)](https://github.com/bazelbuild/remote-apis). Cargo still resolves your dependencies and decides what needs building. You don’t have to write a second set of build rules.

Inspired by Chromium’s [Siso](https://chromium.googlesource.com/build/+/refs/heads/main/siso/README.md), Kiri looks for verified outputs before starting a compiler. You can use it without a server, connect a shared cache, or try remote workers for eligible compiler actions.

## What should happen on the second build?

The default design uses Cargo’s `RUSTC_WRAPPER` mechanism: Cargo invokes Kiri around rustc and still owns the build graph. For an eligible `rustc` invocation, Kiri uses the compiler to discover the exact inputs for that invocation. If you edit a file read by `include_bytes!`, the unit that embeds it must miss; an unrelated library can still hit. On a hit, Kiri checks the expected outputs and their digests before installing them. On an ordinary miss, or when it cannot account for an input, it leaves that compilation to local rustc. An authorized writer can publish a unit as soon as rustc succeeds and all declared outputs are verified. Requested tests still run. If a test fails, Cargo reports the failure and no whole-step result is published; the successful unit remains reusable.

Use a private disk store for one developer, or a shared REAPI store such as NativeLink for a team. Trust only the people or jobs allowed to write results: checking a digest detects changed bytes, not a dishonest writer. The intended default does not require remote workers or a sandbox. See [compiler inputs and writer trust](docs/cache.md#the-ordinary-compiler-cache-design) for the limits.

**Available today:** the experiment below restores a library from a private store on x86-64 or ARM64 Linux. The local walkthrough keeps a Cargo build directory. They are not a general-purpose compiler cache that can be enabled in an arbitrary checkout by setting a store URL.

## Try a restore on Linux (experimental)

Edit an app, delete its `target/`, and see its unchanged library come back from a private store while the test runs again. You need x86-64 or ARM64 Linux, Git, GCC, binutils and Rust installed with rustup. You do not need a server. On macOS, use the [local walkthrough](#try-it-locally-on-linux-or-macos) instead; it keeps a build directory rather than restoring into an empty one.

In a fresh Bash shell, build the worker from this repository:

```sh
git clone https://github.com/kschzt/kiri.git
cd kiri
cargo build --locked --release --features isolated-depfile-experiment --bin kiri-build-worker
worker="$PWD/target/release/kiri-build-worker"
```

Create an app that uses a small library, then build and test it as the **writer**:

```sh
rustup toolchain install 1.94.0 --profile minimal --no-self-update
export RUSTUP_TOOLCHAIN=1.94.0
export RUSTC="$(rustup which rustc)"
export CARGO_INCREMENTAL=0
demo=$(mktemp -d)
export KIRI_NATIVE_METRICS="$demo/events.jsonl"
cd "$demo"
cargo new --bin --vcs none app
cargo new --lib --vcs none leaf
printf 'leaf = { path = "../leaf" }\n' >> app/Cargo.toml
printf 'pub fn answer() -> u32 { 40 }\n' > leaf/src/lib.rs
printf 'fn main() {}\n#[test] fn first() { assert_eq!(leaf::answer() + 1, 41); }\n' > app/src/main.rs
cd app
mkdir -m 700 store
"$worker" --project-run writer "$PWD/store" -- cargo test
```

In the same shell, edit **only the app**, delete the whole target directory, and run as a **reader**:

```sh
printf 'fn main() {}\n#[test] fn edited() { assert_eq!(leaf::answer() + 2, 42); }\n' > src/main.rs
rm -r target
"$worker" --project-run reader "$PWD/store" -- cargo test
grep descriptor_hit "$KIRI_NATIVE_METRICS" | grep -oE '"(crate|phase)":"[^"]*"'
```

The new test runs and passes, and the last command shows that `leaf` was restored:

```text
test edited ... ok
...
"crate":"leaf"
"phase":"descriptor_hit"
```

Cargo still prints `Compiling leaf`, because it asked for that compile; Kiri supplied the stored output instead of starting the compiler. If the last command prints nothing, `leaf` was compiled normally. To check that a changed library is not reused, edit `leaf/src/lib.rs` and run the reader again: no new hit appears.

This is a trial of one private store on one machine, not a setup for shared builds. The store can [miss some compiler inputs](#optional-linux-runner-worker), so delete it when you finish. To return to plain Cargo, start a new shell.

## Optional Linux runner worker

Runner operators can build the separate `kiri-build-worker` binary. Developers submit their normal build to the configured runner; **do not install the worker or set cache credentials on builder seats**. This option does not change `cargo kiri` or Cargo profiles.

```sh
cargo build --locked --release --features runner-worker --bin kiri-build-worker
```

This default worker delegates to the original command. The **isolated depfile experiment** requires a separate build with `--features isolated-depfile-experiment`. There are two ways to run it. `kiri-build-worker --project-run writer|reader STORE -- cargo test` takes a store inside the project and sets the store variables itself; see [project mode](docs/runner-rollout.md#project-mode). `kiri-build-worker --run cargo test` instead needs both `KIRI_STORE_URL=file:///absolute/private/store` and `KIRI_ISOLATED_DEPFILE_STORE=/absolute/private/store` pointing to the same existing canonical directory (runner-owned, mode 0700), with `KIRI_STORE_ROLE=writer` to publish and `reader` to read. Use a fresh private store and disposable targets. A reader hit installs compiler outputs, never a test verdict. An empty target with the same logical paths distinguishes a restore from Cargo retaining an artifact. This experiment has no network store backend; the [combined worker](docs/runner-rollout.md#combined-worker) does.

**Do not use the experiment for shared or production results.** Depfiles can omit assembler `.incbin` inputs and files, environment values or missing paths observed by proc macros. Matching digests prove which bytes were installed, not that every compiler input was captured. Never promote these experimental records into a production cache. A library compiled with `-L native` directories is published only when its finished rlib shows that rustc copied no native archive into it; otherwise it stays local.

For an already-incremental compile, the worker keeps the product local. Both worker builds can keep its incremental state across builds, without a product store. Set `RUSTC_WRAPPER` to the worker, `RUSTC` to the absolute path of the compiler, and `KIRI_INCREMENTAL_ROOT` to a separate, persistent, canonical, runner-owned 0700 directory on local storage. If that directory is missing or unsafe, the original compiler command runs unchanged. Keep this same physical directory across parent and edited builds. The worker changes only the incremental-state argument, not the compiler-visible output, linker or depfile paths. A per-unit lock survives compiler exec; incompatible argument, workspace, target and profile identities get separate state. Rustc decides what is reusable and Cargo still runs the requested tests. Do not delete the directory while any builds use it.

To test the worker on an isolated Linux runner, run `cargo test --locked --release --features isolated-depfile-experiment --bin kiri-build-worker`. The public controls `tests/controls/local_incremental.py` and `tests/controls/ordinary_edit.py` take the release worker and SDK `bin` directory as arguments. The first uses an external `strace` to count compiler invocations; the worker does not start a tracer. The second builds a dependency chain, changes an unrelated package and then a selected upstream source, and executes a fresh consumer in each arm. `tests/controls/native_cc_ar.py` takes the worker alone.

The worker supports native x86-64 and ARM64 GNU/Linux with a Debian-style GCC. `scripts/build-linux-worker.sh aarch64` cross-builds it with a glibc 2.17 floor, and `scripts/check-worker-native.sh WORKER` is a self-contained acceptance run to repeat on the actual host. Products are keyed by architecture, compiler, flags and tool contents. On ARM64, rustc links executables with the system linker, whose inputs the worker does not model, so test harnesses and binaries always compile locally there.

The same ELF caches a build script's C objects and archives: run it as `kiri-build-worker --native-tool cc /usr/bin/cc -- ARGS` (or `ar /usr/bin/ar`), or through a link named `kiri-native-tool` without `--native-tool`. Set `KIRI_NATIVE_CACHE_DIR` to any directory to turn it on; every run restores what is there and adds what it had to build. Anything it does not recognize runs unchanged.

In a four-core Linux app-edit fixture, the best parent-primed reader made the edited test harness runnable in **45.096 s**; unprimed stock Cargo took **234.916 s**. Both ran the named test fresh. These are different starting states, not a comparison with warm Cargo or a production rollout. See [runner measurements and limits](docs/results.md#linux-runner-first-build-after-an-app-edit) for the native reuse regression and the separate full-workspace results, and the [rollout guide](docs/runner-rollout.md) before enabling the worker on a runner.

## Setups available today

| Setup | How to use it | What happens |
|---|---|---|
| **Local cache** | [Keep a private build directory](#using-an-existing-workspace) with `cargo kiri local --cargo-owned`. | Cargo reuses unchanged outputs across edits on your machine. No server needed. |
| **Shared cache** *(experimental)* | Give Cargo the [combined worker](docs/runner-rollout.md#combined-worker) as `RUSTC_WRAPPER` on Linux. | Every compile is looked up first. A miss compiles as usual and is stored. |
| **Remote compilation** *(experimental)* | [`kiri-re cargo build`](docs/remote-execution.md) on Linux. | Every compile, link and build script runs on a worker. |

On Linux and macOS, `kiri test` and `cargo kiri test` both run your workspace-selected Cargo with your arguments and return its exit status. They do not restore or save compiled code, and they do not use `KIRI_STORE_URL`; if it is set, Kiri says so on stderr. See the [measured remote execution results](docs/results.md#remote-execution-which-actions-ran-on-workers).

## Try it locally on Linux or macOS

With Rust and a native linker installed, build the Cargo subcommand from this repository:

```sh
git clone https://github.com/kschzt/kiri.git
cd kiri
cargo install --locked --path . --bin kiri --bin cargo-kiri
```

`cargo kiri --help` lists what each command does on your platform. `kiri` takes the same commands as `cargo kiri`.

For a first run, make a small library and give Kiri a private directory outside the checkout:

```sh
cd "$(mktemp -d)"
cargo new --lib hello-kiri
cd hello-kiri
mkdir -m 700 ../kiri-targets
cargo kiri local "$(cd ../kiri-targets && pwd -P)" test --verbose
```

Run the last command again without editing the project. Look for `local retained` from Kiri and `Fresh hello-kiri` from Cargo: Kiri selected the same target directory, and Cargo reused the compiled library. The tests run both times. Editing `src/lib.rs` in this example selects a different target in default local mode; to keep one target across edits, see [Using an existing workspace](#using-an-existing-workspace). You don’t need a server or credentials, and you can go back to `cargo test` at any point.

### Using an existing workspace

For a trusted workspace with a lockfile, `--cargo-owned` keeps a build directory for that checkout across edits. Cargo decides which crates are out of date, including when a build script needs to run. From the workspace root on ARM64 Linux with the pinned Rust toolchain:

```sh
export PATH="$(rustc +1.100.1 --print sysroot)/bin:$PATH"
cargo fetch --locked
mkdir -m 700 "$HOME/kiri-private"
cargo kiri local --cargo-owned "$HOME/kiri-private" test --workspace --verbose
```

Choose a new private directory on first use; keep it for subsequent runs. Local mode runs your project’s code on your machine and uses Cargo offline. It’s for checkouts you trust. If you already keep a warm `target/`, plain Cargo may be faster. See [local builds](docs/checkout.md) for supported options and configuration.

## Platform support

Linux ARM64 and x86-64 run the regular client tests and the cache. On Apple Silicon and Windows x64 MSVC, only the packaged `local` command is tested; the cache does not run there yet. Cross-compilation is outside the 1.0 scope.

[Remote execution](docs/remote-execution.md) is a separate experiment.

## Getting involved

A useful bug report is a small project, the edit you made, and what happened under both Kiri and plain Cargo. See [Contributing](CONTRIBUTING.md) to get started.

In Finnish, *kiri* is the burst of speed at the end of a race.

[MIT license](LICENSE)
