# Kiri

Kiri lets you reuse Rust build outputs across machines through the [Remote Execution API (REAPI)](https://github.com/bazelbuild/remote-apis). Cargo still resolves your dependencies and decides what needs building. You don’t have to write a second set of build rules.

It makes any Rust project build faster, with or without remote build execution (RBE). Inspired by Chromium’s [Siso](https://chromium.googlesource.com/build/+/refs/heads/main/siso/README.md), Kiri looks for stored outputs before starting a compiler. You can use it without a server, connect a shared cache, or build on remote workers. Any standard REAPI service will do, such as [NativeLink](https://github.com/TraceMachina/nativelink) or [Buildbarn](https://github.com/buildbarn).

To use it, type `kiri` where you would type `cargo`.

> These pages describe Kiri 1.0, which isn't released yet. The [roadmap](ROADMAP.md) lists what the main branch still lacks.

## Try it

You need Linux or macOS, and Rust from [rustup](https://rustup.rs).

```sh
cargo install --locked cargo-kiri
```

This gives you `kiri` and `cargo kiri`. Until the release, install the main branch:

```sh
cargo install --locked --git https://github.com/kschzt/kiri
```

You can also unpack a ready-made program from the [releases](https://github.com/kschzt/kiri/releases) into a folder on your `PATH`, both names together: one is a link to the other. The one for Linux needs glibc 2.17 or later, as in every common distribution since 2014 except Alpine and others with musl; the one for macOS needs version 11 or later.

Then, in any Rust project:

```sh
kiri test
rm -r target
kiri test
```

The second run restores what the first one compiled. Kiri stores it in the seconds after a build; if you delete the folder sooner, for example in a script, run `kiri finish` before that, which waits until all is stored. Your tests run again both times: Kiri keeps programs, never verdicts. `cargo kiri test` does exactly the same.

Every Cargo command works this way: `kiri build --release`, `kiri run`, `kiri clippy`. To leave Kiri out of one build, use `cargo` as before or set `KIRI=off`.

## How it works

`kiri` starts your project's own Cargo and stays in charge until the build is done. Whenever Cargo wants to compile something, Kiri looks up the exact command together with the contents of everything it reads. If the result is known, it is restored. If not, the compile runs as usual and is stored for next time. Change one file, and only what depends on it is compiled.

[How Kiri builds a result](docs/architecture.md) tells the whole story, [the cache](docs/cache.md) explains when a result may be reused, and [why Kiri](docs/why-kiri.md) compares it with sccache, Bazel and Cargo alone.

## Why you get what Cargo would build

- **The key covers what the command read.** That is the command itself, the compiler, the linker and the C tools, the contents of every source and library, the variables that were read, and files that were looked for and not found. If one of them differs, the command runs. File times don't count.
- **If Kiri can't tell what a command read, it doesn't store the result.** The command runs every time, as with Cargo.
- **Every file is checked before it is used.** A missing or damaged entry is a miss, and the command runs.
- **Without a store, you get a plain Cargo build.** The same goes for a store that is slow, full or down, and for a disk that is.
- **Tests always run.** So a restored test program that should fail fails.

A build script or macro that reads something without telling Cargo is a blind spot, for Cargo in a kept target folder as well as for Kiri. [The cache](docs/cache.md#what-the-key-cant-see) says what to do about it. To compare, run the same command with `KIRI=off`.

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

Try it with `kiri build` on one machine, then on another. Add `KIRI_STORE_INSTANCE` if your server has a named instance. For a trial without a server, a folder on a shared disk works too: `KIRI_STORE_URL=file:///a/directory`.

Keep Cargo's home at the same path on every machine. The project and its target folder can be anywhere: dependencies are [shared between folders](docs/cache.md#another-checkout-or-build-folder), your own crates only where the folder is the same.

On a machine that disappears after the build, set `CI=true`. Kiri then stores results beside the build and ends only when all of them are on the server. [Operating a shared store](docs/shared-store.md) says how large the server should be and what happens when it is full or down.

Use `grpcs://` for an encrypted connection. Share a store only among people and machines that trust each other: whoever can write to it decides what the others run.

If you can't start builds with `kiri`, for example because another tool runs Cargo, set `RUSTC_WRAPPER` to the full path of `kiri` instead. The [worker guide](docs/runner-rollout.md) has the details.

Already using sccache or a compiler wrapper of your own? Cargo has room for only one, and Kiri leaves yours in place. It says so in one line and caches only what your wrapper hands on to it, as `kiri /path/to/rustc ARGUMENTS`. If it hands on nothing, remove `RUSTC_WRAPPER` from your environment or `rustc-wrapper` from Cargo's configuration.

## Platforms

Linux on x86-64 and ARM64, and macOS on Apple Silicon, with Rust 1.94 or later. On Windows, `kiri` runs plain Cargo. With `--target` for another platform, checks and libraries are cached and programs are not; that comes [after 1.0](ROADMAP.md).

## Limits

- **What still compiles every time:** [very little](docs/results.md#what-still-compiles-locally) in the public projects that we tried.
- **First build:** up to 0.2 s longer for a small project (4 %), and 0 to 2 % for three larger ones.
- **An edit with your target folder kept:** plain Cargo is hard to beat. Kiri took 7 to 53 ms longer after a small edit and 24 to 120 ms longer after one deep in the project, 6 % at most. In bevy, the largest of the four, they varied too much to tell.
- **Another folder:** your own crates, build scripts, and crates that use a macro are made again there.
- **Your own store** holds 10 GB. A shared one is as large as you make it.
- **A store that hangs** costs a build 3 seconds once, or 30 while something is being sent.
- **Each build script** takes 10 to 14 MB more in the target folder, because a copy of Kiri starts it. On file systems that share copied blocks it takes nothing.
- **State of sixteen versions** is kept for each of your crates and commands, and none for crates that compile in under half a second.

When something is built again and you don't see why, look at [troubleshooting](docs/troubleshooting.md).

## Results

| Project, x86-64, 24 threads | Plain Cargo | Kiri |
|---|---:|---:|
| ripgrep, empty target folder, all stored | 4.10 s | **0.42 s** |
| helix, the same | 24.5 s | **2.07 s** |
| ruff, the same | 49.7 s | **2.20 s** |
| bevy, the same | 80.1 s | **20.9 s** |
| helix, deep edit, empty target folder | 24.4 s | **5.79 s** |
| bevy, the same | 82.2 s | **63.4 s** |
| helix, first build, nothing stored | 24.5 s | 25.0 s |
| helix, deep edit, target folder kept | 3.99 s | 4.13 s |
| NativeLink, first build on one processor, with remote workers | 242 s | **138 s** |

Medians of three to nine rounds on 24 December 2026, with development versions. The last row is a single run a day later; its 24 worker slots are on another machine.

The [results page](docs/results.md) has the ranges and more: remote builds, other projects, a comparison with Bazel, and where Kiri is slower.

## Versions

The [changelog](CHANGELOG.md) says what is new, and what stays the same in every 1.x version.

## Getting involved

A useful bug report is a small project, the edit you made, and what happened under both Kiri and plain Cargo. See [Contributing](CONTRIBUTING.md).

In Finnish, *kiri* is the burst of speed at the end of a race.

[MIT license](LICENSE)
