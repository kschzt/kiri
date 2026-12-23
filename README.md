# Kiri

Kiri lets you reuse Rust build outputs across machines through the [Remote Execution API (REAPI)](https://github.com/bazelbuild/remote-apis). Cargo still resolves your dependencies and decides what needs building. You don’t have to write a second set of build rules.

It makes any Rust project build faster, with or without remote build execution (RBE). Inspired by Chromium’s [Siso](https://chromium.googlesource.com/build/+/refs/heads/main/siso/README.md), Kiri looks for stored outputs before starting a compiler. You can use it without a server, connect a shared cache, or build on remote workers. Any standard REAPI service will do, such as [NativeLink](https://github.com/TraceMachina/nativelink) or [Buildbarn](https://github.com/buildbarn).

To use it, type `kiri` where you would type `cargo`.

> These pages describe Kiri 1.0, which isn't released yet. The [roadmap](ROADMAP.md) lists what the main branch still lacks.

## Try it

You need Linux or macOS, and Rust from [rustup](https://rustup.rs).

```sh
git clone https://github.com/kschzt/kiri.git
cargo install --locked --path kiri --bin kiri --bin cargo-kiri
```

Then, in any Rust project:

```sh
kiri test
rm -r target
kiri test
```

The second run restores what the first one compiled. Your tests run again both times: Kiri keeps programs, never verdicts. `cargo kiri test` does exactly the same.

Every Cargo command works this way: `kiri build --release`, `kiri run`, `kiri clippy`. To leave Kiri out of one build, use `cargo` as before or set `KIRI=off`.

## How it works

`kiri` starts your project's own Cargo and stays in charge until the build is done. Whenever Cargo wants to compile something, Kiri looks up the exact command together with the contents of everything it reads. If the result is known, it is restored. If not, the compile runs as usual and is stored for next time. Change one file, and only what depends on it is compiled.

If something can't be cached, or a store doesn't answer, you get a normal Cargo build. [How Kiri builds a result](docs/architecture.md) tells the whole story, [the cache](docs/cache.md) explains when a result may be reused, and [why Kiri](docs/why-kiri.md) compares it with sccache, Bazel and Cargo alone.

## Three ways to use it

| | What you set | What you get |
|---|---|---|
| **On your own** | nothing | A local store in your cache folder (`~/.cache/kiri` on Linux, `~/Library/Caches/kiri` on macOS), at most 10 GB. |
| **With a team or CI** | `KIRI_STORE_URL` | What one machine built, the others restore. |
| **With remote workers** | also `KIRI_REMOTE=on` | What isn't stored yet is compiled [on a worker](docs/remote-execution.md), and stored for everyone. |

A shared store is any REAPI service. Give Kiri its address:

```sh
export KIRI_STORE_URL=grpc://cache.example:50051
```

Keep Cargo's home at the same path on every machine. The project and its target folder can be anywhere: dependencies are [shared between folders](docs/cache.md#another-checkout-or-build-folder), your own crates only where the folder is the same.

Use `grpcs://` for an encrypted connection. Share a store only among people and machines that trust each other: whoever can write to it decides what the others run.

If you can't start builds with `kiri`, for example because another tool runs Cargo, set Cargo's `RUSTC_WRAPPER` to the worker instead. The [worker guide](docs/runner-rollout.md) has the details.

Already using sccache or a compiler wrapper of your own? Cargo has room for only one, and Kiri leaves yours in place. It says so in one line and caches only what your wrapper hands on to it, as `kiri /path/to/rustc ARGUMENTS`. If it hands on nothing, remove `RUSTC_WRAPPER` from your environment or `rustc-wrapper` from Cargo's configuration.

## Platforms

Linux on x86-64 and ARM64, and macOS on Apple Silicon. On Windows, `kiri` runs plain Cargo. With `--target` for another platform, checks and libraries are cached and programs are not; that comes [after 1.0](ROADMAP.md).

## Results

| Build | Plain Cargo | Kiri |
|---|---:|---:|
| Small app with SQLite, zstd and ring, new build folder, x86-64 | 10.7 s | **0.9 s** |
| The same on ARM64 | 15.0 s | **1.7 s** |

One run each, with the cache already filled. The [results page](docs/results.md) has more, including remote builds, the comparison with Bazel, and where Kiri is slower.

## Getting involved

A useful bug report is a small project, the edit you made, and what happened under both Kiri and plain Cargo. See [Contributing](CONTRIBUTING.md).

In Finnish, *kiri* is the burst of speed at the end of a race.

[MIT license](LICENSE)
