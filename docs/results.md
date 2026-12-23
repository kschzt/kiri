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

`cargo kiri local` keeps a build folder and leaves the decision to Cargo. These runs check that nothing stale is reused, not that Kiri is faster: with a kept folder, plain Cargo was faster in two of the three rows that compare them. Linux ARM64, Rust 1.100.1, one run each, 14 December.

| Project and edit | Kiri | Cargo, same folder kept | Cargo, empty folder | Compiler runs |
|---|---:|---:|---:|---:|
| [ripgrep](https://github.com/BurntSushi/ripgrep/tree/3e85c6c148fdce38a99ceeb9d2780dc7b03b4a4f), command-line edit | 3.0 s | 2.3 s | 14.0 s | 2 / 2 / 64 |
| ripgrep, library edit | 3.9 s | 3.5 s | 13.8 s | 4 / 4 / 64 |
| Serde `0233d417`, change in the derive macro | 3.2 s | 3.6 s | 7.5 s | 23 / 23 / 57 |
| BLAKE3 `3d2992d47ca4`, change in its C code | 1.3 s | – | 6.3 s | 1 / – / 63 |

All 603 ripgrep tests gave the same result as with plain Cargo, including one made to fail on purpose. So did the Serde and BLAKE3 tests, including the ones their edits break.

## Measuring it yourself

`scripts/check-projects.py WORKER scripts/check-projects.toml WORKDIR` builds the pinned public projects in that list with plain Cargo and with Kiri. It prints what was restored, why anything was not, and any file, message or test verdict that differs. For your own measurements:

- Name the revision, the command, the toolchain and the number of jobs.
- Say what each side started with: an empty or a kept build folder, an empty or a filled cache.
- Compare against plain Cargo from the same starting point, and stop the clock at the same result.
- Include an edit that must make a test fail. A stale result would pass it.
- Use a real edit in a real checkout. File times from an unpacked archive can make an edit look older than the last build.

Results for modes that no longer exist are in the [history of this page](https://github.com/kschzt/kiri/commits/main/docs/results.md).
