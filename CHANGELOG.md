# Changelog

What changes for you from one version of Kiri to the next. Versions follow [Semantic Versioning](https://semver.org), for what is listed under [what stays stable](#what-stays-stable).

## 1.0.0, not released yet

The first release. Type `kiri` where you would type `cargo`, and what was compiled before is restored.

- **Any Cargo command:** `kiri build`, `kiri test`, `kiri clippy` and the others take Cargo's own arguments and give Cargo's own output and exit status. `cargo kiri build` is the same.
- **What is restored:** libraries, proc macros, programs, test programs, doctests, `cargo check`, Clippy with its warnings, and the runs of build scripts, so bundled C code is not compiled again. Tests always run.
- **All at once:** if nothing changed since a stored build, everything comes back [with one lookup](docs/architecture.md#the-whole-request), and Cargo finds it fresh.
- **After an edit** in an empty target folder, rustc goes on from the [incremental state](docs/cache.md#incremental-builds) of the most similar sources that a store has.
- **A local store without any setting,** at most 10 GB, in your cache folder.
- **A shared store** with `KIRI_STORE_URL`: any service with the Remote Execution API, or a folder.
- **Remote workers** with `KIRI_REMOTE=on`, on Linux, for compiles, links, Clippy and build scripts. Results have the same keys as local ones, so everyone shares them.
- **For CI:** with `CI` set, `kiri` ends when everything is stored. With `KIRI_SAVE=later`, `kiri finish` waits instead, once for the whole job.
- **Why something was compiled:** `kiri build -v` names the input that changed.

It needs Rust 1.94 or later, on Linux (x86-64 and ARM64) or macOS (Apple Silicon). On Windows `kiri` runs plain Cargo. [What still compiles every time](docs/results.md#what-still-compiles-locally) is on the results page.

### What stays stable

In every 1.x version:

- **Commands:** `kiri` and `cargo kiri` with any Cargo command, `kiri finish`, and `kiri` as Cargo's `RUSTC_WRAPPER`. The exit status is Cargo's.
- **Variables:** those in the table of the [worker guide](docs/runner-rollout.md#set-it-up), with their meaning. A variable that isn't there can change at any time.
- **Your builds:** Kiri never changes what a Cargo command builds.

These can change in any version:

- **Whether a stored result is still used after an update of Kiri.** Most updates leave the keys as they are. When one has to change them, the first build after it compiles again, and the changelog says so. You never have to empty a store, and different versions can use one store at the same time.
- **The wording of Kiri's own lines,** the events in the metrics file, and the files in a store.
- **The Rust library in the package.** It is there for Kiri's own programs.
- **The oldest supported Rust version,** in a minor version (1.1, 1.2).
