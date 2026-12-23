# Results

Everything here can be repeated on public projects. Each table says what was compared and how often it ran. Where Kiri loses, the number is here too.

Measured in December 2026 with development builds. A single run shows the size of an effect, not a precise speedup.

## New build folder, filled cache

`cargo test` on a small app with eight crates.io dependencies, among them SQLite, zstd and ring. The build folder is empty; the cache is a directory on the same machine. Rust 1.94.0, one run each, on shared machines.

| | x86-64, 6 jobs | ARM64, 4 jobs |
|---|---:|---:|
| Plain Cargo | 10.7 s | 15.0 s |
| **Kiri** | **0.9 s** | **1.7 s** |

Most of the gain comes from build scripts that compile C code:

| Build script | x86-64: run / restored | ARM64: run / restored |
|---|---:|---:|
| `libsqlite3-sys` | 7.3 s / 0.04 s | 5.0 s / 0.10 s |
| `zstd-sys` | 4.7 s / 0.05 s | 6.0 s / 0.10 s |
| `ring` | 0.96 s / 0.02 s | 0.93 s / 0.04 s |

Filling the cache costs a little: 5 to 60 ms per build script before Cargo goes on, with uploads in the background. A script that takes only a few milliseconds can cost more to restore than to run.

## Public projects, everything already built

The first build fills the store. The same build then runs again with an empty target folder. Seconds; the store is a folder on the same machine, ARM64 Linux, each project with its own Rust version. One run each, and other work ran on the machine.

| Project | `build` | `check` | `clippy` | `build --release` |
|---|---:|---:|---:|---:|
| bevy | 142.1 → **16.3** | 49.2 → **3.1** | 49.0 → **3.2** | 243.2 → **7.1** |
| nativelink | 103.0 → **5.9** | | | |
| ruff | 71.8 → **3.0** | 36.9 → **2.7** | 39.7 → **2.5** | 226.7 → **2.5** |
| helix | 51.7 → **3.1** | 21.7 → **1.4** | 24.2 → **1.7** | 77.1 → **1.7** |
| pydantic-core | 22.0 → **1.0** | 14.1 → **0.6** | 14.5 → **0.6** | 54.0 → **0.7** |
| rustfmt | 13.8 → **0.8** | 6.4 → **0.5** | 6.7 → **0.5** | 21.1 → **0.5** |
| tokio | 7.0 → **0.5** | 5.9 → **0.4** | 6.4 → **0.4** | 6.6 → **0.4** |
| ripgrep | 6.8 → **0.5** | 3.4 → **0.4** | 3.6 → **0.4** | 11.1 → **0.4** |
| blake3 | 3.8 → **0.5** | 3.1 → **0.5** | 3.4 → **0.5** | 4.3 → **0.5** |
| embassy, for a microcontroller | 12.6 → **7.6** | 10.7 → **6.5** | 10.8 → **6.5** | 12.6 → **8.4** |

- **What is restored:** every compile and build script, with two exceptions. One small Clippy run in ruff reads files that Kiri doesn't follow. In embassy only what runs on the host was restored: this version did not yet store checks and libraries for another `--target`, as Kiri does now.
- **The files are the same.** We compared what `build` and `build --release` leave behind with a plain Cargo build at the same path, without incremental compilation. No file differed, leaving out the few that also differ between two plain builds. embassy's release build is not part of this: our script had given the two builds different settings.
- **Tests gain less,** because the tests themselves still run and documentation tests are not stored yet: `cargo test` took 86.1 → 53.5 s in tokio, 96.7 → 24.7 s in bevy and 70.5 → 6.5 s in ruff.
- **After an edit, your own target folder is still faster** than an empty one with Kiri. For `cargo test --no-run` after an edit in one of ruff's inner crates, plain Cargo with its folder took 10.9 s, and Kiri with an empty folder 49.0 s. This version of Kiri did not store [compiler state](cache.md#incremental-builds) yet; the edits will be measured again.

## A second worktree

`cargo build` in one Git worktree fills the store, then the same build runs in another worktree with an empty target folder. ARM64, 4 jobs, Rust 1.94.0, without incremental compilation; medians of alternating rounds.

| Project | Rounds | Compiles restored | Plain Cargo | Kiri | Processor time |
|---|---:|---:|---:|---:|---:|
| ripgrep 14.1.1 | 3 | 29 of 39 | 6.9 s | **3.3 s** | 21 s → 8 s |
| ripgrep, release | 3 | 29 of 39 | 18.0 s | **9.1 s** | 66 s → 30 s |
| bat 0.25.0 | 3 | 131 of 143 | 24.9 s | **13.2 s** | 74 s → 28 s |
| bat, release | 3 | 157 of 167 | 63.2 s | **46.7 s** | 147 s → 79 s |
| ruff 0.12.0 | 3 | 290 of 414 | 87.6 s | **61.8 s** | 388 s → 293 s |

The other crates are compiled again, and all build scripts run again: [their results can depend on the folder](cache.md#another-checkout-or-build-folder). In bat's release build that is mostly C code. For ripgrep, bat (both builds) and ruff, every file was compared with a plain Cargo build in that worktree. None differed, leaving out files that also differ between two plain builds.

The first build, with an empty store, takes as long as before. These are the same rounds, except where noted, with the version of Kiri before this feature next to it:

| Project | Plain Cargo | Kiri before | Kiri |
|---|---:|---:|---:|
| ripgrep | 6.9 s | 7.2 s | 7.2 s |
| ripgrep, release | 18.1 s | 18.4 s | 18.6 s |
| bat | 25.0 s | 26.3 s | 25.9 s |
| bat, release | 65.0 s | 65.3 s | 65.5 s |
| ruff | 85.6 s | 86.4 s | 88.0 s |

For bat's release build, both versions of Kiri were measured again in eight rounds, in turn: they are 0.2 s apart, within the spread. The other rows are three rounds, which can't settle a difference of 1 or 2 s; ruff's rounds were 85.9 to 88.3 s before and 86.0 to 88.5 s after.

## Remote builds with NativeLink

The `nativelink` executable, about 550 compiler and build-script actions. Every one runs on a worker; the client has one CPU and starts no compiler or linker. Client and server are on the same machine. Three runs each.

| Build | Mean |
|---|---:|
| From scratch, empty store | 102.9 s (98.1–105.7) |
| Nothing changed, empty build folder | 8.1 s |
| One-line edit, empty build folder | 13.5 s |
| One-line edit, existing build folder | 6.7 s |

The build from scratch can't get much faster by adding workers. Its longest chain is 19 actions, each waiting for the one before.

The last three rows use NativeLink's `tcp_nodelay` setting, which the [guide](remote-execution.md) recommends.

## Compressed transfer

A shared store can send objects over 512 KiB compressed, if the [server offers it](cache.md). Restoring Kiri's own debug build then takes 164 MB instead of 626 MB. NativeLink 1.9.5 on the same ARM64 machine; a small proxy limits the connection, without added delay. Other tests ran on that machine at the same time, so a few tenths of a second mean little. Restored twice.

| | Uncompressed | Compressed |
|---|---:|---:|
| The build, 1 Gbit/s | 11.9, 12.1 s | **8.5, 8.5 s** |
| The build, 10 Gbit/s | 8.1, 7.7 s | 8.0, 8.0 s |
| The build, no limit | **7.5, 7.5 s** | 8.1, 8.2 s |
| One file of 1.18 GB, 1 Gbit/s | 9.5, 9.5 s | **3.9, 3.9 s** |
| One file of 1.18 GB, 10 Gbit/s | **1.6, 1.1 s** | 6.1, 5.8 s |
| One file of 1.18 GB, no limit | **1.7, 1.0 s** | 3.9, 4.0 s |

Compression pays on slow or metered connections. On a fast one it gains nothing for an ordinary build, and a single very large file gets several times slower, because one processor core has to compress it.

## Compared with Bazel

**An older Kiri, 18 December.** It ran only a few of its compiles on workers and the rest on the client. The same comparison with fully remote Kiri is being repeated and will replace this table. Don't compare these times with the ones above: the machines and network differ.

Both tools built the same `nativelink` executable from revision [`f22e642f`](https://github.com/TraceMachina/nativelink/tree/f22e642f2a416d091888955525edbabc9e8e4513), with Bazel 9.3.1 and NativeLink workers on another machine. The clock stops when the program passes the same check. Two runs each, in both orders.

| Client CPUs / worker slots | Build | Bazel | Older Kiri |
|---|---|---:|---:|
| 1 / 24 | From scratch | 314.7 s, 297.6 s | 302.4 s, 292.0 s |
| 1 / 24 | One edit, empty build folder | **207.7 s, 180.5 s** | 296.9 s, 297.1 s |
| 6 / 6 | From scratch | 369.9 s, 402.3 s | **128.6 s, 129.5 s** |
| 6 / 6 | One edit, empty build folder | **117.7 s, 115.4 s** | 127.6 s, 128.8 s |

After an edit, Bazel was faster: it reused 2,285 results, and Kiri almost none. From scratch with six slots, Kiri was faster, but Bazel does more work there. It ran 2,287 actions, against 498 compiler runs for Kiri, partly because the project's Bazel setup brings its own C and C++ toolchain. On that client, plain Cargo needed 116.4 and 117.2 s.

## Are the right things rebuilt?

These runs used `kiri local`, an older mode that kept a build folder and left the decision to Cargo. It has since been removed. They check that nothing stale is reused, not that Kiri is faster: with a kept folder, plain Cargo was faster in two of the three rows that compare them. Linux ARM64, Rust 1.100.1, one run each, 14 December.

| Project and edit | Kiri | Cargo, same folder kept | Cargo, empty folder | Compiler runs |
|---|---:|---:|---:|---:|
| [ripgrep](https://github.com/BurntSushi/ripgrep/tree/3e85c6c148fdce38a99ceeb9d2780dc7b03b4a4f), command-line edit | 3.0 s | 2.3 s | 14.0 s | 2 / 2 / 64 |
| ripgrep, library edit | 3.9 s | 3.5 s | 13.8 s | 4 / 4 / 64 |
| Serde `0233d417`, change in the derive macro | 3.2 s | 3.6 s | 7.5 s | 23 / 23 / 57 |
| BLAKE3 `3d2992d47ca4`, change in its C code | 1.3 s | – | 6.3 s | 1 / – / 63 |

All 603 ripgrep tests gave the same result as with plain Cargo, including one made to fail on purpose. So did the Serde and BLAKE3 tests, including the ones their edits break.

## Measuring it yourself

See [how to measure Kiri](measuring.md).

Results for modes that no longer exist are in the [history of this page](https://github.com/kschzt/kiri/commits/main/docs/results.md).
