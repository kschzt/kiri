# Roadmap

Kiri should make any Rust project build faster, with no setup: on one laptop, with a shared cache, or with remote workers. The [design](docs/architecture.md) is the same for all three.

## Before 1.0

The main branch has the build session, a local store that needs no configuration, a shared store, compiler state from the most similar sources, and reuse of checks, Clippy runs, libraries, macros, programs, tests and build-script runs, on Linux and macOS. The other pages already describe these too, but they are still to come:

1. **Documentation tests** from the cache.
2. **The rest of remote building.** `KIRI_REMOTE=on` [runs compiles, links and Clippy](docs/remote-execution.md) on a REAPI service, on Linux, under the same keys as local runs. Still missing: build scripts on workers, choosing a worker by its platform, telling a busy service from a dead one, and more compiles at once than your machine has processors. Workers on another machine than the client are not tested yet, and speed is not measured.
3. **The whole request first.** A build that is already known is restored at once, and Cargo runs its tests.
4. **An answer to "why was this compiled?"** Which input changed, in Cargo's terms. Until then, [events](docs/troubleshooting.md) say what was restored, what was not, and why a result was not stored, but a miss doesn't name the input that differs.
5. **A release.** There is no version number, package or ready-made program yet; you install from source.

## What 1.0 has to show

- **Correct:** the same result and test verdicts as plain Cargo, for edits that must miss as well as for hits.
- **Never slower in daily use** than plain Cargo with a warm target directory. Not reached: an edit deep in a project [takes 3 to 6 % longer](docs/results.md#an-edit-target-folder-kept).
- **Faster than plain Cargo** after an edit on an empty runner, on several public projects. So far in [four projects on one machine](docs/results.md#an-edit-empty-target-folder). In bevy, loading gigabytes of compiler state takes most of the gain away after a deep edit.
- **Faster than Bazel** on the same project and hardware. The target is half of Bazel's time for a cold build, for restoring the same revision on an empty machine, and for a build after an edit, each reported separately. It is a target, not a result. The [last comparison](docs/results.md#compared-with-bazel) is from an older Kiri and has to be repeated.
- **Complete:** a list of what still compiles locally on real projects, and what it costs.

## After 1.0

Programs linked for another platform, and the cache on Windows. Until then `kiri` runs plain Cargo on Windows.

To help, see [Contributing](CONTRIBUTING.md).
