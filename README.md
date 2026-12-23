# Kiri

Kiri lets you reuse Rust build outputs across machines through the [Remote Execution API (REAPI)](https://github.com/bazelbuild/remote-apis). Cargo still resolves your dependencies and decides what needs building. You don’t have to write a second set of build rules.

Inspired by Chromium’s [Siso](https://chromium.googlesource.com/build/+/refs/heads/main/siso/README.md), Kiri looks for verified outputs before starting a compiler. You can use it without a server, connect a shared cache, or try remote workers for eligible compiler actions.

## What should happen on the second build?

The default design uses Cargo’s `RUSTC_WRAPPER` mechanism: Cargo invokes Kiri around rustc and still owns the build graph. For an eligible `rustc` invocation, Kiri uses the compiler to discover the exact inputs for that invocation. If you edit a file read by `include_bytes!`, the unit that embeds it must miss; an unrelated library can still hit. On a hit, Kiri checks the expected outputs and their digests before installing them. On an ordinary miss, or when it cannot account for an input, it leaves that compilation to local rustc. An authorized writer can publish a unit as soon as rustc succeeds and all declared outputs are verified. Requested tests still run. If a test fails, Cargo reports the failure and no whole-step result is published; the successful unit remains reusable.

Use a private disk store for one developer, or a shared REAPI store such as NativeLink for a team. Trust only the people or jobs allowed to write results: checking a digest detects changed bytes, not a dishonest writer. The intended default does not require remote workers or a sandbox. See [compiler inputs and writer trust](docs/cache.md#the-ordinary-compiler-cache-design) for the limits.

**Available today:** on Linux, Cargo can use Kiri as its compiler wrapper, with a store on disk or a shared one. It restores libraries, proc macros, binaries and the results of build scripts. What it cannot restore is built as usual.

## Try a restore on Linux (experimental)

Edit an app, delete its `target/`, and see its unchanged library come back from a store while the test runs again. You need x86-64 or ARM64 Linux, Git, GCC and Rust installed with rustup. On macOS, use the [local walkthrough](#try-it-locally-on-linux-or-macos) instead; it keeps a build directory rather than restoring into an empty one.

In a fresh shell, build the worker and point it at a store:

```sh
git clone https://github.com/kschzt/kiri.git
cd kiri
cargo build --locked --release --features runner-worker --bin kiri-build-worker
export RUSTC_WRAPPER="$PWD/target/release/kiri-build-worker"
export KIRI_STORE_URL="file://$HOME/.cache/kiri-store"
export CARGO_INCREMENTAL=0
```

Create an app that uses a small library, and test it:

```sh
demo=$(mktemp -d)
cd "$demo"
cargo new --bin --vcs none app
cargo new --lib --vcs none leaf
printf 'leaf = { path = "../leaf" }\n' >> app/Cargo.toml
printf 'pub fn answer() -> u32 { 40 }\n' > leaf/src/lib.rs
printf 'fn main() {}\n#[test] fn first() { assert_eq!(leaf::answer() + 1, 41); }\n' > app/src/main.rs
cd app
cargo test
```

Now edit **only the app**, delete the whole target directory, and test again:

```sh
printf 'fn main() {}\n#[test] fn edited() { assert_eq!(leaf::answer() + 2, 42); }\n' > src/main.rs
rm -r target
KIRI_NATIVE_METRICS="$demo/events.jsonl" cargo test
grep library_hit "$demo/events.jsonl" | grep -oE '"(crate|phase)":"[^"]*"'
```

The new test runs and passes, and the last command shows that `leaf` was restored:

```text
test edited ... ok
...
"crate":"leaf"
"phase":"library_hit"
```

Cargo still prints `Compiling leaf`, because it asked for that compile; Kiri supplied the stored output instead of starting the compiler. If you edit `leaf/src/lib.rs` as well, `leaf` is compiled again. To return to plain Cargo, start a new shell.

The [worker guide](docs/runner-rollout.md) lists all settings, what is restored and the known limits. `scripts/build-linux-worker.sh aarch64` cross-builds the worker for older distributions, with a glibc 2.17 floor.

The same program caches a build script's C objects and archives: run it as `kiri-build-worker --native-tool cc /usr/bin/cc -- ARGS` (or `ar /usr/bin/ar`), or through a link named `kiri-native-tool` without `--native-tool`. Set `KIRI_NATIVE_CACHE_DIR` to any directory to turn it on. Anything it does not recognize runs unchanged.

## Results

| Build | Plain Cargo | Kiri |
|---|---:|---:|
| Small app with SQLite, zstd and ring, new build folder, x86-64 | 10.7 s | **0.9 s** |
| The same on ARM64 | 15.0 s | **1.7 s** |

One run each, with the cache already filled. The [results page](docs/results.md) has more, including remote builds, the comparison with Bazel, and where Kiri is slower.

## Setups available today

| Setup | How to use it | What happens |
|---|---|---|
| **Local cache** | [Keep a private build directory](#using-an-existing-workspace) with `cargo kiri local --cargo-owned`. | Cargo reuses unchanged outputs across edits on your machine. No server needed. |
| **Shared cache** *(experimental)* | Give Cargo the [combined worker](docs/runner-rollout.md#combined-worker) as `RUSTC_WRAPPER` on Linux. | Every compile is looked up first. A miss compiles as usual and is stored. |
| **Remote compilation** *(experimental)* | [`kiri-re cargo build`](docs/remote-execution.md) on Linux. | Every compile, link and build script runs on a worker. |

On Linux and macOS, `kiri test` and `cargo kiri test` both run your workspace-selected Cargo with your arguments and return its exit status. They do not restore or save compiled code, and they do not use `KIRI_STORE_URL`; if it is set, Kiri says so on stderr. See the [measured remote execution results](docs/results.md#remote-builds-with-nativelink).

## Try it locally on Linux or macOS

With Rust and a native linker installed, build the Cargo subcommand from this repository:

```sh
git clone https://github.com/kschzt/kiri.git
cd kiri
cargo install --locked --path . --bin kiri --bin cargo-kiri
```

`cargo kiri --help` lists what each command does on your platform. `kiri` takes the same commands as `cargo kiri`.

For a first run, make a small library and give Kiri a directory outside the checkout:

```sh
cd "$(mktemp -d)"
cargo new --lib hello-kiri
cd hello-kiri
cargo kiri local ../kiri-targets test --verbose
```

Run the last command again without editing the project. Look for `local retained` from Kiri and `Fresh hello-kiri` from Cargo: Kiri selected the same target directory, and Cargo reused the compiled library. The tests run both times. Editing `src/lib.rs` in this example selects a different target in default local mode; to keep one target across edits, see [Using an existing workspace](#using-an-existing-workspace). You don’t need a server or credentials, and you can go back to `cargo test` at any point.

### Using an existing workspace

For a trusted workspace with a lockfile, `--cargo-owned` keeps a build directory for that checkout across edits. Cargo decides which crates are out of date, including when a build script needs to run. From the workspace root on ARM64 Linux with the pinned Rust toolchain:

```sh
export PATH="$(rustc +1.100.1 --print sysroot)/bin:$PATH"
cargo fetch --locked
cargo kiri local --cargo-owned "$HOME/kiri-targets" test --workspace --verbose
```

Keep the directory for later runs. Local mode runs your project’s code on your machine and uses Cargo offline. It’s for checkouts you trust. If you already keep a warm `target/`, plain Cargo may be faster. See [local builds](docs/checkout.md) for supported options and configuration.

## Platform support

Linux ARM64 and x86-64 run the regular client tests and the cache. On Apple Silicon and Windows x64 MSVC, only the packaged `local` command is tested; the cache does not run there yet. Cross-compilation is outside the 1.0 scope.

[Remote execution](docs/remote-execution.md) is a separate experiment.

## Getting involved

A useful bug report is a small project, the edit you made, and what happened under both Kiri and plain Cargo. See [Contributing](CONTRIBUTING.md) to get started.

In Finnish, *kiri* is the burst of speed at the end of a race.

[MIT license](LICENSE)
