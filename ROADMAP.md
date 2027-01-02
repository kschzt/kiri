# Roadmap

Kiri should make any Rust project build faster, with no setup: on one laptop, with a shared cache, or with remote workers. The [design](docs/architecture.md) is the same for all three.

## Before 1.0

The main branch has the build session, a local store that needs no configuration, a shared store, compiler state from the most similar sources, and reuse of checks, Clippy runs, libraries, macros, programs, tests, doctests and build-script runs, on Linux and macOS. [Remote building](docs/remote-execution.md) is there too, on Linux and off by default: `KIRI_REMOTE=on` runs compiles, links and Clippy on a REAPI service, under the same keys as local runs. The other pages already describe the following as well, but it is still to come:

1. **A release.** The [package](CHANGELOG.md) and a workflow for ready-made programs are prepared, but not published yet; you install [from the main branch](README.md#try-it).

## What 1.0 has to show

- **Correct:** the same result and test verdicts as plain Cargo, for edits that must miss as well as for hits.
- **Never slower in daily use** than plain Cargo with a warm target directory. Not reached: an edit [takes 7 to 120 ms longer, up to 6 %](docs/results.md#an-edit-target-folder-kept).
- **Faster than plain Cargo** after an edit on an empty runner, on several public projects. So far in [four projects on one machine](docs/results.md#an-edit-empty-target-folder). In bevy, loading gigabytes of compiler state takes most of the gain away after a deep edit.
- **Faster than Bazel** on the same project and hardware. The target is half of Bazel's time for a cold build, for restoring the same revision on an empty machine, and for a build after an edit, each reported separately. Not reached in every step of [one project](docs/results.md#compared-with-bazel). With all processors of the client, Kiri took 66 % of the time for a cold build, 62 % for the same revision and 42 to 68 % after an edit. On one processor with remote workers, with a [later version](docs/results.md#the-edits-again-with-a-later-version), it was 55 %, 15 %, and in a kept folder 67 % after a deep edit and 86 to 94 % after a leaf edit. Until everything is stored, a leaf edit takes 93 to 97 %. In an empty folder, measured before, it was 27 to 39 % after an edit.
- **Complete:** a [list of what still compiles locally](docs/results.md#what-still-compiles-locally) on real projects, and what it costs.

## After 1.0

- **Signing in to a remote service.**
- **Programs linked for another platform.**
- **The cache on Windows.** Until then `kiri` runs plain Cargo there.

To help, see [Contributing](CONTRIBUTING.md).
