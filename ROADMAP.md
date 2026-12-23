# Roadmap

Kiri should make any Rust project build faster, with no setup: on one laptop, with a shared cache, or with remote workers. The [design](docs/architecture.md) is the same for all three.

## Before 1.0

In this order, because reuse has to be complete before speed can follow:

1. **The session.** `kiri build` stays in charge of the whole build, with a local store that needs no configuration.
2. **Every kind of work.** Test programs, `cargo check`, Clippy, C-compatible and dynamic libraries, examples, benches and documentation, beside the libraries, macros, programs and build-script runs that are reused already.
3. **Remote building inside the same build.** A miss can run on any standard REAPI service and is stored under the same key as a local run. The separate `kiri-re` command goes away.
4. **The whole request first.** A build that is already known is restored at once, and Cargo runs its tests.
5. **Fast first edits on a new machine.** Compiler state is stored like any other output and fills Cargo's empty state folder, so an edit deep in a project doesn't compile everything above it from nothing.
6. **An answer to "why was this compiled?"** Which input changed, in Cargo's terms.
7. **macOS**, with the same experience as Linux.

## What 1.0 has to show

- **Correct:** the same result and test verdicts as plain Cargo, for edits that must miss as well as for hits.
- **Never slower in daily use** than plain Cargo with a warm target directory.
- **Faster than plain Cargo** after an edit on an empty runner, on several public projects.
- **Faster than Bazel** on the same project and hardware. The target is half of Bazel's time for a cold build, for restoring the same revision on an empty machine, and for a build after an edit, each reported separately. It is a target, not a result; the [results](docs/results.md) show where we stand.
- **Complete:** a list of what still compiles locally on real projects, and what it costs.

## After 1.0

Cross-compilation, and the cache on Windows. Until then `kiri` runs plain Cargo on Windows.

To help, see [Contributing](CONTRIBUTING.md).
