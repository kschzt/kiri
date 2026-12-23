# Roadmap

Kiri should make any Rust project build faster, with no setup: on one laptop, with a shared cache, or with remote workers. The [design](docs/architecture.md) is the same for all three.

## Before 1.0

The main branch has the build session, a local store that needs no configuration, a shared store, and reuse of libraries, macros, programs, tests and build-script runs on Linux. The other pages already describe these too, but they are still to come:

1. **`cargo check`, Clippy, documentation tests and `--target` with your own platform** from the cache.
2. **Fast first edits on a new machine.** Compiler state is stored like any other output and fills Cargo's empty state folder, so an edit deep in a project doesn't compile everything above it from nothing.
3. **Remote building inside the same build.** `KIRI_REMOTE=on` runs a miss on any standard REAPI service and stores it under the same key as a local run. Until then, a separate experimental program, `kiri-re`, builds remotely.
4. **macOS**, with the same experience as Linux. Until then, `kiri` runs plain Cargo there.
5. **The whole request first.** A build that is already known is restored at once, and Cargo runs its tests.
6. **Sharing between folders.** The same project in two different folders shares its results. Until then, the paths must be the same.
7. **An answer to "why was this compiled?"** Which input changed, in Cargo's terms.

## What 1.0 has to show

- **Correct:** the same result and test verdicts as plain Cargo, for edits that must miss as well as for hits.
- **Never slower in daily use** than plain Cargo with a warm target directory.
- **Faster than plain Cargo** after an edit on an empty runner, on several public projects.
- **Faster than Bazel** on the same project and hardware. The target is half of Bazel's time for a cold build, for restoring the same revision on an empty machine, and for a build after an edit, each reported separately. It is a target, not a result; the [results](docs/results.md) show where we stand.
- **Complete:** a list of what still compiles locally on real projects, and what it costs.

## After 1.0

Cross-compilation, and the cache on Windows. Until then `kiri` runs plain Cargo on Windows.

To help, see [Contributing](CONTRIBUTING.md).
