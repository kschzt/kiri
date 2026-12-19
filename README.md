# Kiri

Kiri lets you reuse Rust build outputs across machines through the [Remote Execution API (REAPI)](https://github.com/bazelbuild/remote-apis). Cargo still resolves your dependencies and decides what needs building. You don’t have to write a second set of build rules.

Inspired by Chromium’s [Siso](https://chromium.googlesource.com/build/+/refs/heads/main/siso/README.md), Kiri looks for verified outputs before starting a compiler. You can use it without a server, connect a shared cache, or try remote workers for eligible compiler actions.

## Three ways to use Kiri

| Setup | How to use it | What happens |
|---|---|---|
| **Local cache** | [Keep a private build directory](#using-an-existing-workspace) with `cargo kiri local --cargo-owned`. | Cargo reuses unchanged outputs across edits on your machine. No server needed. |
| **Shared cache** | Run `cargo kiri test --workspace --tests` on a [configured writer, then a reader](#share-builds-between-runners). | The writer publishes the build. On a hit, the reader verifies the outputs and runs the tests fresh. A read-only miss stops. |
| **Shared cache + RBE pool** *(experimental)* | On an authorized setup, run the [fixed compiler trial](docs/rustc-execution.md): `kiri-rustc-re execute`, then `kiri-rustc-re expect-cache-hit`. | The first run requests worker execution; a verified client cache hit on the second needs no dispatch. This trial does not build arbitrary workspaces. |

On an unmanaged Linux or macOS checkout, `kiri test` and `cargo kiri test` both run your workspace-selected Cargo. Connecting a cache does not enable workers. See the [architecture diagram](docs/architecture.md#intended-architecture-avoid-the-action-first) and [measured RE results](docs/results.md#remote-execution-which-actions-ran-on-workers).

## Try it locally on Linux

With Rust and a native linker installed, build the Cargo subcommand from this repository:

```sh
git clone https://github.com/kangas-ai/kiri.git
cd kiri
cargo install --locked --path . --bin kiri --bin cargo-kiri
```

For a first run, make a small library and give Kiri a private directory outside the checkout:

```sh
cd "$(mktemp -d)"
cargo new --lib hello-kiri
cd hello-kiri
mkdir -m 700 ../kiri-targets
cargo kiri local "$(cd ../kiri-targets && pwd -P)" test --verbose
```

Run the last command again without editing the project. Look for `local retained` from Kiri and `Fresh hello-kiri` from Cargo: Kiri selected the same target directory, and Cargo reused the compiled library. The tests run both times. Editing `src/lib.rs` in this example selects a different target in default local mode; to keep one target across edits, see [Using an existing workspace](#using-an-existing-workspace). You don’t need a server or credentials, and you can go back to `cargo test` at any point. The [five-minute walkthrough](docs/learn.md) takes this a step further: make the test fail without changing a line of Rust.

### Using an existing workspace

For a trusted workspace with a lockfile, `--cargo-owned` keeps a build directory for that checkout across edits. Cargo decides which crates are out of date, including when a build script needs to run. From the workspace root on ARM64 Linux with the pinned Rust toolchain:

```sh
export PATH="$(rustc +1.100.1 --print sysroot)/bin:$PATH"
cargo fetch --locked
mkdir -m 700 "$HOME/kiri-private"
cargo kiri local --cargo-owned "$HOME/kiri-private" test --workspace --verbose
```

Choose a new private directory on first use; keep it for subsequent runs. Local mode runs your project’s code on your machine and uses Cargo offline. It’s for checkouts you trust. If you already keep a warm `target/`, plain Cargo may be faster. See [local builds](docs/checkout.md) for supported options and configuration.

## Share builds between runners

To use an existing [REAPI](https://github.com/bazelbuild/remote-apis) cache in CI, set up one runner as a **writer** and another as a **read-only client**. Give them the same source revision and [pinned build environment](docs/sdk.md). Once configured, run this on the writer and then on the reader:

```sh
cargo kiri test --workspace --tests
```

The writer compiles and publishes the outputs. The reader looks up the requested build, checks the downloaded files and runs the tests on its own machine. This mode uses the source snapshot selected by the runner’s policy, not whatever happens to be in the current directory. A read-only hit needs no remote worker. To see whether it helped, time the reader through verified output and report fresh test execution separately; downloaded bytes alone do not tell you how long the runner waited. See the [shared-cache setup guide](docs/native-buildbarn.md) and [restore timing guide](docs/performance.md#time-a-cold-runner-with-a-warm-cache).

### Workspace mode and unit mode

By default, Kiri uses **workspace mode**: Cargo builds the targets you ask for, and Kiri caches their outputs together. This works well when another runner needs the same build. In the NativeLink trial, a fresh reader restored the test programs in 9.3 seconds; running the tests took another 43.9 seconds. Changing one application file, however, meant the whole build missed the cache.

**Unit mode** (`--kiri-units`) caches individual compiler outputs. Suppose a test uses two libraries and you edit just one. Kiri can fetch the unchanged library and rebuild the edited one and the test. It learns the compiler commands from Cargo, so the first build does extra work. This mode is experimental and currently limited to [selected native `test --lib` builds](docs/planner.md#where-the-model-stops).

Our first priority for 1.0 is reuse **after an edit**: if only the application changed, an empty runner should not have to compile its unchanged dependencies. In a [Linux ARM64 ripgrep trial](docs/results.md#first-edit-with-only-the-parent-on-private-disk), a release build of Kiri restored `regex-syntax` from the parent after an edit. That saved one additional compile in each of two suites, with the same fresh test outcomes as Cargo. The empty runner finished slightly ahead of clean Cargo in both suites, but one observation per suite does not establish a repeatable speedup. Cargo with a retained target was faster in both.

## Platform support

Linux ARM64 and x86-64 run the regular client tests. The configured shared-cache trials use Linux ARM64. The packaged CLI also runs native `local` tests on Apple Silicon and Windows x64 MSVC. On Apple Silicon and Windows x64 MSVC, the packaged CLI is tested with the pinned toolchain and a retained `--cargo-owned` workspace target. The [Windows probe](docs/qualification.md#windows-local-mode-qualification) compares a dependency edit and a runtime-only edit with clean Cargo. Neither native host has qualified parent-only shared-cache reuse. Cross-compilation is outside the 1.0 scope; see the [roadmap](ROADMAP.md) for the distinction between experiments and supported workflows.

[Remote execution](docs/remote-execution.md) is a separate experiment. In the shared-cache example above, a cache miss does not send a compiler job to a remote worker.

## Getting involved

A useful bug report is a small project, the edit you made, and what happened under both Kiri and plain Cargo. See [Contributing](CONTRIBUTING.md) to get started. If you’re curious how Kiri decides which files to fetch, the [planner walkthrough](docs/planner.md) is a good place to start.

In Finnish, *kiri* is the burst of speed at the end of a race.

[MIT license](LICENSE)
