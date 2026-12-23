# Sharing results between folders

*Design. A prototype is on this branch; it is not merged.*

Today every absolute path is in the key, so a second checkout or worktree restores nothing. Most of that is unnecessary. A registry crate is compiled from the Cargo home, and its library is byte for byte the same in every checkout of one user.

**Recommendation: build it.** It needs no option, changes no command, and restores only what plain Cargo would have written in that folder. It does not help a project's own crates, and by itself it does not help between users whose Cargo homes differ.

## The rule

A *place* is one of four folders: the target directory, the Cargo home, the toolchain, and the directory a command runs in. The worker finds them from the command. After a compile it searches the outputs for them:

- **Not found:** the result does not depend on that place. The key names it by a symbol, and every folder shares the entry.
- **Found:** the result is *bound* to that place. Its real path is in the key, as today.

Outputs are stored exactly as the compiler wrote them and are never patched. Only dep-info and messages, which are text about the build, are stored with symbols and written back with this folder's paths.

## In the pipeline

| Step | Change |
|---|---|
| selector | Paths in arguments, variables and the working directory are written with symbols. |
| reads | Names are stored with symbols. The pipeline stores the set `bound` beside them. |
| key | The kind's key, plus the real path of each bound place. Still one lookup of the list and one of the result. |
| install | Dep-info and messages get this folder's paths. |

This is one service, `places.rs`, and a few lines in `pipeline.rs`. A kind only says which of its outputs is text.

## When a search is not enough

An output can depend on a path without containing it. We found these cases, and each has a rule:

| Case | Rule |
|---|---|
| rustc reports that a source read a variable such as `OUT_DIR` | Bind the places in its value. `rustversion` needs this: its macro library differs per target directory and shows no path. |
| A macro was loaded; it can hash what it sees | Bind its working directory and those in `OUT_DIR` and `CARGO_MANIFEST_DIR`. |
| A build script starts a compiler | Bind the directory the script runs in. rustc hashes that directory into the metadata of a probe, as `rustix` does. |
| LLVM bitcode (LTO), which packs text at any bit offset | Search for the packed forms too. `bat` in release needs this. |
| Compressed debug sections, or a compressed file from a build script | Bind every place. |
| A path with spaces, quotes or similar | Never replaced, so it stays in the key. |

Without the second rule, the control finds a wrong library and a wrong program; without the third, a wrong file in `OUT_DIR`. **What remains:** a build script that writes a hash of its own `OUT_DIR` would be replayed with the other folder's hash. We have not seen one. It would be wrong in the same way as a script that reads something it does not declare.

## Numbers

Share of units that plain Cargo builds byte-identical in two checkouts with their own target directories, and their share of rustc's processor time (Rust 1.94.0, ARM64):

| Project | Registry and git crates | The project's own crates | All rustc time |
|---|---|---|---|
| ripgrep, dev | 29 of 29 | 1 of 10 | 69% |
| ripgrep, release | 29 of 29 | 1 of 10 | 56% |
| bat, dev (C code) | 139 of 140 | 1 of 3 | 93% |
| bat, release | 164 of 164 | 2 of 3 | 95% |
| ruff, dev | 350 of 369 | 5 of 50 | 49% |

What the prototype brings: processor seconds of a dev or release build with plain Cargo, and of the same build in a second checkout after the first filled the store (ARM64, Rust 1.94.0, 4 jobs):

| Project | Plain | Second checkout | Units restored |
|---|---|---|---|
| ripgrep, dev | 22.5 | 9.0 | 30 of 39 |
| ripgrep, release | 71.0 | 32.7 | 30 of 39 |
| bat, dev | 78.8 | 30.2 | 136 of 143 |
| bat, release | 155.8 | 39.1 | 162 of 167 |
| ruff, dev | 365.5 | 243.6 | 342 of 409 |
| uv, dev | 373.4 | 225.0 | 394 of 479 |

The hosts were shared with other work, so we do not compare elapsed time. No file differed from plain Cargo's in these builds, and in the same builds with Rust 1.100.1 (ruff in dev only, uv not run). Files that already differ between two plain builds in one folder cannot be compared and are left out. In ruff that includes six of its own libraries.

What else could share, from the same builds:

- **Another target directory, same checkout:** ripgrep 100%, bat 93%, ruff 52% of rustc time.
- **Another Cargo home:** 0 to 1%. Nearly every library names its source folder.
- **Another project:** 0 to 3% between ripgrep, bat and ruff, and 6 to 7% between uv and ruff. Every unit with the same `-C metadata` was byte-identical, but the lock files pick different versions, so few match.

`-C metadata` and `-C extra-filename` were the same in both checkouts and both homes for every unit, except five of ruff's that also change between two builds in one folder.

## Between users: `trim-paths`

Cargo 1.101 stabilised `profile.trim-paths`. When a project sets it, Cargo itself removes the paths, and the rule above finds nothing to bind. Kiri needs no setting for it. Identical rustc time with another checkout *and* another Cargo home, dev, 1.102 beta:

| | off | `"object"` | `"all"` |
|---|---|---|---|
| ripgrep | 1% | 20% | 100% |
| bat | 0% | 5% | 96% |

With `"all"`, the prototype restored 39 of 39 ripgrep units and 128 of 143 bat units into another checkout with another Cargo home. For ruff it was 299 of 409, and processor time fell from 362 to 262 seconds. Script runs are not shared then, because a script runs in its package's folder inside the Cargo home.

With `"object"`, metadata keeps the real paths for compiler messages, so libraries still differ. Cargo discusses `"object"` as a later default ([cargo#17586](https://github.com/rust-lang/cargo/issues/17586)); that alone would not make libraries shareable. `"all"` also changes the paths in compiler messages, so it is the project's choice. We should document it and never set it.

## Others

- **sccache** removes configured base directories from the key and does not look at the output. Its [documentation](https://github.com/mozilla/sccache/blob/main/docs/Rust.md) says a crate that contains `CARGO_MANIFEST_DIR` can then carry another checkout's path.
- **Bazel** (`rules_rust`) and **Buck2** pass `--remap-path-prefix`. Bazel's path mapping and Buck2's content-based paths then remove the configuration from output paths. They own the command; we do not.
- **Cargo** has an accepted [goal](https://rust-lang.github.io/rust-project-goals/2026/cargo-cross-workspace-cache.html) for a cache shared by workspaces, at first for simple crates on nightly.

## Remote compiles

A remote compile keeps the same rule by running at the client's real paths, in a mount namespace on the worker. Then nothing is remapped.

- **Real paths equal plain Cargo.** ripgrep: 0 of 77 files differ on 1.94.0 and 0 of 84 on 1.100.1. bat: 0 of 301. The remote worker itself, on NativeLink in dev: 0 of 776 library files, once it also sends the dependency sources that rustc reads to expand their macros.
- **A worker that cannot mount** maps its own folder back with `--remap-path-prefix`. What the user sees is the same: on NativeLink, in dev and release, compiler messages and a panic with its backtrace had the same text, and the finished program differed only in an embedded build time and the build ID, which also differ between two plain builds.
- **The files in between are not the same.** In release, 402 `.rlib`, 402 `.rmeta`, 29 macro libraries and 45 build-script programs differed from plain Cargo. We looked inside one macro library: 16 bytes of rustc metadata and the build ID. The others are not examined.

**This is the one place where the rule bends.** The current plan is to let these results use the normal key, so a local build can restore them. The strict alternative is a separate key for them, which only such workers share. The owner decides.

Local compiles are never remapped.

## Checking it

`python3 -I tests/controls/two_folders.py WORKER SDK_BIN` builds a project in one folder, restores it in another, and compares every file with a plain build there. The generated project has crates that include, print, hash and expand paths. `--public` takes two checkouts of a real project.

Two things make plain Cargo's own output vary, and the control allows for them. Some scripts leave files with random names or print in another order. And rustc's metadata can depend on which files are already in `deps`: `serde_json` comes out in another order if `serde_derive_internals` was finished first.
