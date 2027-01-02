# Results

Everything here can be repeated on public projects. Each table says what was compared and how often it ran. Where Kiri loses, the number is here too.

Measured in December 2026 and January 2027 with development builds, each section with the version of its day. The first section is the newest. A single run shows the size of an effect, not a precise speedup.

## What still compiles locally

30 December 2026, version [`49abc77a`](https://github.com/kschzt/kiri/commit/49abc77a), Rust 1.100.1 (nativelink 1.97.1), on an x86-64 machine with 24 threads. Eleven public projects, `build`, `test --no-run` and `clippy` with Cargo's own settings; the projects, their commits and packages are in [`check-projects.toml`](../scripts/check-projects.toml). One run each while others used the machine, so take the seconds as sizes and the counts as exact.

### The same source again, in an empty target folder

**9,584 of 9,588 commands were restored.** 4 ran again, with 0.8 s of 7,156 s.

| Project | Commands | Compiler time | Compiled again |
|---|---:|---:|---:|
| ripgrep | 228 | 58 s | 0 |
| serde | 126 | 43 s | 0 |
| blake3 | 210 | 32 s | 0 |
| tokio | 417 | 423 s | 0 |
| atuin | 2,989 | 2,852 s | 0 |
| pydantic-core | 375 | 198 s | 0 |
| helix | 1,073 | 365 s | 0 |
| embassy (no tests) | 284 | 55 s | **3, 0.5 s** |
| nativelink | 1,491 | 788 s | 0 |
| ruff | 1,149 | 718 s | **1, 0.3 s** |
| bevy | 1,246 | 1,624 s | 0 |

"Compiler time" adds up what the commands took in plain Cargo. How long the builds take is in the [next tables](#same-source-empty-target-folder).

- **embassy's 3 are its programs,** linked for a microcontroller. Kiri doesn't restore programs for another platform yet; their libraries it does.
- **ruff's one is Clippy** on `annotate_snippets`, which turns on a lint that reads other packages' manifests. Kiri can't tell which.
- **Also not stored, but in none of these projects:** what the [worker guide](runner-rollout.md#set-it-up) lists under "What always runs".

### With remote workers, from an empty store

Built with `KIRI_REMOTE=on`. The service, NativeLink 1.10.3 with 16 slots, ran on the same machine. The three commands of a project are added up, and each cell has the number of commands and their time. atuin and helix ran with the version above, the others with [`e3c72918`](https://github.com/kschzt/kiri/commit/e3c72918), the one before.

| Project | On workers | Build scripts, on the client | Other commands on the client |
|---|---:|---:|---:|
| ripgrep | 189, 77 s | 39, 0.4 s | 0 |
| serde | 100, 169 s | 26, 3.4 s | 0 |
| blake3 | 172, 97 s | 38, 4.5 s | 0 |
| tokio | 400, 403 s | 17, 0.6 s | 0 |
| atuin | 2,697, 2,107 s | 277, 572.6 s | **15, 347.5 s** |
| pydantic-core | 321, 164 s | 54, 1.1 s | 0 |
| helix | 963, 410 s | 110, 5.4 s | 0 |
| embassy (no tests) | 190, 63 s | 52, 1.1 s | **42, 92.9 s** |
| nativelink | 1,365, 1,378 s | 126, 48.9 s | 0 |
| ruff | 1,049, 933 s | 99, 92.7 s | 1, 0.0 s |
| bevy | 1,120, 1,245 s | 126, 23.7 s | 0 |

Of Cargo's 9,588 commands, 8,566 ran on workers. 964 were build scripts, and 58 others stayed on the client, with 440 s of 7,486 s of compiler time:

| Why it stayed | Commands | Time | Where |
|---|---:|---:|---|
| **A macro starts a program.** `rstest` asks Cargo where the workspace is, through `proc-macro-crate`. What a program reads on a worker could be something else than here. | 15 | 347.5 s | atuin, all test programs with `rstest` |
| **The compile reads a variable of yours.** `DEFMT_LOG` is set under `[env]` in the project's Cargo configuration, and a worker gets [only some variables](remote-execution.md#what-happens). | 39 | 92.9 s | embassy |
| **Programs linked for another platform** | 3 | 0.0 s | embassy |
| **The Clippy lint from above** | 1 | 0.0 s | ruff |

- **The first two rows are gone since then:** a macro can start programs on a worker, and a worker gets the variables of the project's own `[env]`. On 30 December 2026, from an empty store with Rust 1.100.1, all 902 compiles of atuin's library and program tests ran on workers, and so did all 229 of three embassy programs with `build` and `clippy`, without counting the linking of those programs. Of the build scripts, 91 of 93 and 52 of 52 did. The two others read `.git/HEAD`, and Kiri sends nothing from `.git`, because it can hold a token. Apart from Kiri's launchers for build scripts, Cargo's own note about rustc, and what also differs between two plain builds, the files had the same contents as with plain Cargo.
- **After an edit, such a compile now needs one attempt.** A workspace of 15 small members with Rust 1.100.1, 24 slots on a second machine in the same network, incremental compilation off, 12 edits each in turns on 30 December 2026, median and range. `cargo check` of a crate with eight `sqlx::query!` offline: 0.57 s (0.54–0.58) with workers, 0.69 s (0.68–0.72) with the version before, which tried in vain each time, 0.12 s (0.11–0.12) with plain Cargo. `cargo test --no-run` of a crate with 20 `rstest` tests: 0.71 s (0.70–0.72), 1.79 s (1.74–1.81) and 0.13 s (0.13–0.15). So for crates this small a worker always costs time. The first build needed seven attempts for sqlx and four for rstest.
- **Build scripts** always ran on the client in this version; [now they run on workers too](#build-scripts-on-workers). It was 964 runs with 754 s, of which 573 s are atuin's, mostly the C code of SQLite and Lua. Some start the compiler to try it out; those 70 tiny compiles stay too and are not in the table.
- **Restored results don't need a worker.** This is the cost of the first build only.

## Compared with Bazel

26 December 2026, development version [`1f085be1`](https://github.com/kschzt/kiri/commit/1f085be1), and for one processor a newer one, named there. Both tools built the `nativelink` executable from revision [`f22e642f`](https://github.com/TraceMachina/nativelink/tree/f22e642f2a416d091888955525edbabc9e8e4513), Kiri with Cargo and Bazel 9.3.1 with the project's own rules, both with Rust 1.97.1. The client is an x86-64 machine with 24 threads (Core i7-13700T). The store and the workers, NativeLink 1.10.3, are on a second one (Ryzen 9 5900X) in the same 1 Gbit/s network, and send large files compressed to both tools.

Medians of three rounds, with the fastest and the slowest. The tools took turns in a changing order, each with a store of its own. The leaf edit changes a message in `src/lib.rs`, and 2 compiles run again in both tools. The deep edit changes one in `nativelink-error`, and 10 run again. After every step the program had to pass the same check, and to show both edits.

**One setting of the workers wasn't NativeLink's default in the earlier runs.** In all runs here with worker slots except [the latest](#the-edits-again-with-a-later-version), for both tools, the worker's store had `fast_direction: get`. A worker then downloads again what it made itself. That makes the link of the program slower: in one round, a worker laid out its inputs in 1.29 s, and in 0.14 s with the default.

**Kiri was faster with all processors of the client, in every step. On one processor with remote workers it was faster in five of six steps, and the leaf edit in a kept folder was a tie.** Until everything is stored, Bazel wins that one. [A later version](#the-edits-again-with-a-later-version) was faster in every step that it was measured in, also until everything is stored.

### All processors of the client

Kiri compiles on the client and uses only the store. Bazel ran in two ways: the same, and also with 6 worker slots, where it starts an action on both sides and takes the first result. Kiri can't use both at once, so the 6 slots stood idle for it.

| Step | Bazel | Bazel and 6 slots | Kiri |
|---|---:|---:|---:|
| From scratch, empty store | 101.8 s (96.6–104.5) | 224.7 s (219.9–225.9) | **66.9 s** (66.4–67.7) |
| Same source, empty folder | 8.9 s (8.8–9.0) | 60.9 s (60.3–62.7) | **5.5 s** (5.4–5.5) |
| Leaf edit, folder kept | 7.4 s (7.4–7.5) | 4.1 s (4.0–4.1) | **2.8 s** (2.8–2.9) |
| Deep edit, folder kept | 24.9 s (24.9–25.0) | 23.3 s (23.3–23.4) | **10.3 s** (10.3–10.8) |
| Leaf edit, empty folder | 14.9 s (14.9–15.0) | 14.4 s (14.3–14.5) | **7.3 s** (7.2–7.3) |
| Deep edit, empty folder | 34.7 s (34.4–34.7) | 39.2 s (39.1–39.3) | **14.7 s** (14.6–15.2) |

With the slots, Bazel ran about 490 to 530 actions again for the same source. It doesn't store what the client's side wins.

### One processor and 24 worker slots

1 January 2027, version [`0f22c978`](https://github.com/kschzt/kiri/commit/0f22c978). The rest is as above, with three rounds.

Every command ran on a worker, with both tools: from scratch 2,287 actions of Bazel, and 496 compiles and 47 build scripts of Kiri; after the leaf edit 2 with each, after the deep edit 10 with each. For the same source none ran.

Until the build ends. A time is bold if every round was faster than every round of the other tool:

| Step | Bazel | Kiri | Kiri, `CARGO_INCREMENTAL=0` |
|---|---:|---:|---:|
| From scratch, empty store | 193.9 s (191.4–195.6) | **118.2 s** (115.2–118.4) | **111.1 s** (109.8–111.5) |
| Same source, empty folder | 49.8 s (49.6–50.2) | **7.8 s** (7.8–7.8) | **7.8 s** (7.8–8.0) |
| Leaf edit, folder kept | 7.6 s (7.4–7.6) | 7.5 s (7.5–7.5) | 8.0 s (7.9–8.0) |
| Deep edit, folder kept | 34.3 s (34.3–34.4) | **25.0 s** (25.0–25.2) | 37.9 s (37.6–38.1) |
| Leaf edit, empty folder | 54.4 s (53.9–54.8) | **14.7 s** (14.7–14.7) | **15.6 s** (15.5–15.6) |
| Deep edit, empty folder | 81.6 s (81.5–81.7) | **31.6 s** (31.5–31.7) | **45.7 s** (45.5–46.4) |

Until everything is stored, so that another machine can use it:

| Step | Bazel | Kiri | Kiri, `CARGO_INCREMENTAL=0` |
|---|---:|---:|---:|
| From scratch, empty store | 194.0 s (191.4–195.6) | **125.3 s** (122.4–125.6) | **118.3 s** (116.8–118.3) |
| Same source, empty folder | 49.8 s (49.6–50.2) | **11.4 s** (11.3–11.5) | **11.4 s** (11.3–11.5) |
| Leaf edit, folder kept | **7.6 s** (7.5–7.7) | 8.7 s (8.7–8.8) | 9.3 s (9.1–9.3) |
| Deep edit, folder kept | 34.4 s (34.3–34.4) | **26.6 s** (26.6–26.7) | 39.5 s (39.2–39.8) |
| Leaf edit, empty folder | 54.5 s (53.9–54.9) | **16.0 s** (15.9–16.0) | **16.8 s** (16.7–16.9) |
| Deep edit, empty folder | 81.7 s (81.6–81.8) | **33.3 s** (33.3–33.4) | **47.4 s** (47.0–48.1) |

Bazel also sets up its external repositories before every build in an empty folder. That took **32.2 s (31.8–33.0)** and is in neither table. This is Kiri's share of Bazel's time, by the medians and with Cargo's default settings:

| Step | Until the build ends | with Bazel's set-up | Until everything is stored | with Bazel's set-up |
|---|---:|---:|---:|---:|
| From scratch, empty store | 61 % | 52 % | 65 % | 55 % |
| Same source, empty folder | 16 % | 9 % | 23 % | 14 % |
| Leaf edit, folder kept | 99 % | – | 115 % | – |
| Deep edit, folder kept | 73 % | – | 78 % | – |
| Leaf edit, empty folder | 27 % | 17 % | 29 % | 18 % |
| Deep edit, empty folder | 39 % | 28 % | 41 % | 29 % |

- **The leaf edit in a kept folder is a tie, and the closest step.** Until everything is stored, Kiri loses it. Of its 7.5 s, 3.3 s are the compiler and the linker, in two compiles that wait for each other. The rest is Cargo, preparing them, the state and the transfer.
- **After the leaf edit Kiri stores for another 1.3 s.** It computes the key of the finished program and sends it, 39 MB. That can't overlap the build, because the program is the last thing the build makes. Since then it is [no longer sent](#the-edits-again-with-a-later-version).
- **Without incremental compilation Kiri loses the deep edit in a kept folder.** Cargo compiles incrementally by default, so leave that setting alone here.
- **A worker now goes on from the compiler's state,** which it gets from the store and leaves there. In the same rounds, the version before ([`f285d9cc`](https://github.com/kschzt/kiri/commit/f285d9cc)) took 45.9 s for the deep edit in a kept folder and 53.8 s in an empty one, against 25.0 s and 31.6 s now. From scratch there is no difference beyond the spread: 117.2 s (116.9–119.8) before and 118.2 s (115.2–118.4) now. But leaving the state does cost time there: the last five compiles, which wait for each other, took 36.6 s before and 37.5 s now, added up.
- **Kiri moves more data:** from scratch the client received 567 MB and sent 747 MB, against 55 and 479 MB with Bazel. Over a slow line that would count. What it sends, counted by file in one run of a later version: 270 MB of Rust toolchain, Clang and lld, 232 MB of the crates' sources, 112 MB of the system's C compiler, headers and libraries, 61 MB of the project's own and generated files, 6 MB of Kiri itself and 3 MB of results. Those are sent once: after the leaf edit in an empty folder the client sent 4 MB.

#### The edits again, with a later version

2 January 2027, three rounds with both tools and NativeLink's default for the worker's store. Kiri took part twice: as version [`6c53add9`](https://github.com/kschzt/kiri/commit/6c53add9), "before", and with one change more, which keeps the pieces of a program in the local store as the worker packed them. Here the folder is kept after an edit. The first leaf edit comes right after a client that had nothing else restored the folder, and the second one comes after the deep edit. Bold means that every round was faster than every round of Bazel.

Until the build ends:

| Step | Bazel | Kiri before | Kiri |
|---|---:|---:|---:|
| From scratch, empty store | 194.1 s (193.0–196.0) | **107.8 s** (107.0–109.2) | **107.5 s** (107.2–107.8) |
| Same source, empty folder | 49.3 s (48.9–49.9) | **7.5 s** (7.3–8.0) | **7.5 s** (7.4–7.9) |
| Leaf edit | 7.3 s (7.3–7.4) | **6.4 s** (6.3–6.4) | **6.3 s** (6.3–6.4) |
| Deep edit | 33.4 s (33.4–33.5) | **22.5 s** (22.3–22.7) | **22.4 s** (22.4–22.6) |
| Second leaf edit | 6.7 s (6.7–6.7) | **6.3 s** (6.2–6.5) | **6.3 s** (6.3–6.3) |

Until everything is stored:

| Step | Bazel | Kiri before | Kiri |
|---|---:|---:|---:|
| From scratch, empty store | 194.2 s (193.0–196.0) | **114.5 s** (113.6–115.9) | **113.8 s** (113.7–114.0) |
| Same source, empty folder | 49.3 s (49.0–50.0) | **11.3 s** (11.2–11.4) | **11.2 s** (11.1–11.3) |
| Leaf edit | 7.4 s (7.3–7.5) | **7.1 s** (7.1–7.1) | **6.8 s** (6.8–6.9) |
| Deep edit | 33.4 s (33.4–33.6) | **23.7 s** (23.4–23.7) | **23.3 s** (23.2–23.4) |
| Second leaf edit | 6.8 s (6.7–6.8) | 6.8 s (6.7–7.0) | **6.6 s** (6.5–6.6) |

**Kiri was faster than Bazel in every round of every step.** The closest step is the second leaf edit until everything is stored: 6.58 s (6.54–6.59) against 6.75 s (6.70–6.75). In three rounds on 1 January, with version [`59e5c6f8`](https://github.com/kschzt/kiri/commit/59e5c6f8), Bazel had won it with 6.6 s (6.6–6.6) against 6.8 s (6.7–6.9), and the first leaf edit was a tie.

The change saves time only after the build, when Kiri stores the finished program: 0.25 s in the first leaf edit and 0.2 s in the second. Before, the client packed the program again for its local store, although it had just received it packed. In the other steps there is no difference beyond the spread.

With `fast_direction: get`, in three rounds on 1 January, with version [`59e5c6f8`](https://github.com/kschzt/kiri/commit/59e5c6f8):

| Step | Until the build ends: Bazel | Kiri | Until everything is stored: Bazel | Kiri |
|---|---:|---:|---:|---:|
| From scratch, empty store | 193.6 s (193.4–194.3) | **111.9 s** (110.3–112.0) | 193.6 s (193.5–194.4) | **118.4 s** (116.8–118.8) |
| Same source, empty folder | 49.2 s (48.5–49.8) | **7.4 s** (7.3–7.6) | 49.2 s (48.5–49.8) | **11.0 s** (10.9–11.0) |
| Leaf edit | 7.5 s (7.4–7.6) | **6.8 s** (6.7–6.8) | 7.6 s (7.5–7.6) | 7.5 s (7.4–7.5) |
| Deep edit | 34.6 s (34.4–34.6) | **23.9 s** (23.9–24.0) | 34.7 s (34.4–34.7) | **24.9 s** (24.9–25.1) |
| Second leaf edit | 6.9 s (6.9–7.0) | **6.3 s** (6.3–6.4) | 7.0 s (6.9–7.0) | **6.8 s** (6.8–6.9) |

There the first leaf edit was a tie until everything is stored, and Kiri won the second one. With the default and the same version of Kiri, Bazel's second leaf edit became 0.35 s faster until the build ends, and Kiri's 0.05 s.

**With the worker in memory, Bazel gains more.** In three rounds on 2 January 2027 for each tool, everything that the worker keeps and works in was either on its disk or in memory (`tmpfs`). Until the build ends, bold if every round was faster than every round on the disk:

| Step | Bazel, disk | memory | Kiri, disk | memory |
|---|---:|---:|---:|---:|
| From scratch, empty store | 196.2 s (194.1–198.3) | **173.2 s** (171.8–173.9) | 108.9 s (107.8–109.0) | **104.9 s** (104.8–106.0) |
| Same source, empty folder | 49.7 s (49.4–50.4) | 49.7 s (49.2–50.5) | 7.5 s (7.4–7.8) | 7.8 s (7.4–8.0) |
| Leaf edit | 7.4 s (7.3–7.5) | 7.4 s (7.3–7.5) | 6.6 s (6.4–6.6) | **6.3 s** (6.2–6.3) |
| Deep edit | 33.9 s (33.7–34.0) | **33.2 s** (33.0–33.5) | 22.6 s (22.6–22.8) | **21.8 s** (21.7–21.8) |
| Second leaf edit | 6.7 s (6.6–6.8) | 6.7 s (6.6–6.8) | 6.3 s (6.3–6.4) | **6.2 s** (6.2–6.3) |

NativeLink writes each file that a worker receives or makes to the disk at once, and lays out the inputs of every command anew. Bazel runs 2,287 commands from scratch and Kiri 543, so it has more of both to save. In this set-up, the numbers to compare from scratch are Bazel's 173.2 s and Kiri's 104.9 s. Until everything is stored, Kiri was faster in every round too, except in the second leaf edit, which was a tie: this version didn't keep the pieces of a program yet. At the end of a round, the worker's files took 7.1 GB with Bazel and 4.7 GB with Kiri. Kiri was version [`6c53add9`](https://github.com/kschzt/kiri/commit/6c53add9).

Two changes made the difference to the version in the tables further up, each measured in rounds of its own, with `get`:

- **A worker prepares a compile more quickly.** One that runs a macro, or links with a linker of the project's own, gets copies of the files that it may change. They are now made several at a time, and the disk needn't write each at once. In three rounds of [`9236b48f`](https://github.com/kschzt/kiri/commit/9236b48f) and [`2e07c659`](https://github.com/kschzt/kiri/commit/2e07c659) the leaf edit went from 7.4 s (7.2–7.4) to 6.8 s (6.8–6.8), the deep one from 24.5 s (24.4–24.9) to 23.9 s (23.9–24.5), and from scratch it went from 117.4 s (116.8–117.5) to 111.0 s (110.4–111.8). Without incremental compilation, in three other rounds without Bazel, the leaf edit went from 7.6 to 6.8 s and the deep one from 37.6 to 36.2 s. The later version has one more change, [for slow lines](https://github.com/kschzt/kiri/pull/189), which isn't measured apart here.
- **A program that a worker linked isn't sent again.** The worker leaves it in the store in packed pieces, and now it stays there as those. Three more rounds, without Bazel, of [`3deb2765`](https://github.com/kschzt/kiri/commit/3deb2765) and of the version with this change. Until everything is stored:

  | Step | Before | Since then | Sent before | Since then |
  |---|---:|---:|---:|---:|
  | From scratch, empty store | 118.1 s (116.6–119.7) | 116.3 s (116.2–118.0) | 747 MB | 708 MB |
  | Leaf edit, folder kept | 7.9 s (7.9–8.0) | **7.4 s** (7.4–7.5) | 41 MB | 2 MB |
  | Deep edit, folder kept | 25.6 s (25.5–25.7) | **25.1 s** (25.0–25.2) | 45 MB | 6 MB |
  | Leaf edit, empty folder | 14.4 s (14.4–14.5) | **14.0 s** (13.8–14.3) | 43 MB | 4 MB |
  | Deep edit, empty folder | 31.2 s (31.1–31.5) | **30.7 s** (30.5–30.8) | 47 MB | 8 MB |

  Until the build ends there is no difference beyond the spread. Of the 0.7 s that Kiri still needs after the leaf edit, 0.4 s are the key of the finished program.

The first edit after a restore costs more. In the rounds of `2e07c659`, without the restore in between, the leaf edit took 6.2 s (6.2–6.2) and the deep one 23.2 s (23.2–23.2). Part of it is the compiler's state: the client doesn't know yet how long a compile takes at best, so a worker packs and stores the state again, once for each crate.

Another part was asking rustc what a library can load, before the first compile that used it went to a worker. Kiri now knows that from the command that made the library. On 1 January 2027, in three rounds without Bazel, with NativeLink's default for the worker's store, of [`1f06523c`](https://github.com/kschzt/kiri/commit/1f06523c) and of the version with this change, until the build ends:

| Step | Before | Since then |
|---|---:|---:|
| From scratch, empty store | 108.5 s (108.3–109.8) | 106.9 s (106.6–108.4) |
| Same source, empty folder | 7.8 s (7.4–7.8) | 7.4 s (7.4–7.8) |
| First leaf edit after it | 6.6 s (6.6–6.6) | **6.3 s** (6.3–6.4) |

From scratch the client used 28.7 s of processor time instead of 35.6 s. For the same source there is no difference beyond the spread. Until everything was stored it took 11.2 s (11.1–11.4) instead of 11.1 s (11.0–11.2).

A build script often runs more than once on a worker, as it takes another way after each file that it finds. Kiri now ends a run that can no longer count. On 2 January 2027, three rounds of [`1cc3b91f`](https://github.com/kschzt/kiri/commit/1cc3b91f) and of the version with this change, until the build ends:

| Step | Before | Since then |
|---|---:|---:|
| From scratch, empty store | 108.6 s (107.6–109.0) | **103.4 s** (103.2–104.2) |
| Same source, empty folder | 7.5 s (7.4–7.8) | 7.8 s (7.4–7.8) |
| First leaf edit after it | 6.4 s (6.3–6.6) | 6.6 s (6.5–7.1) |
| Deep edit, folder kept | **22.6 s** (22.2–23.0) | 23.2 s (23.0–23.3) |

The script of `aws-lc-sys` was done after 17.4 s (17.2–17.6) instead of 31.4 s (31.0–32.3). The first deep edit got slower, although no script runs there. About half of that is the compiler's state: two crates compile faster from scratch now, so their edit takes more than a third of that time, and then the worker packs and stores it again. The rest isn't explained. In 300 runs of one compile each, the program that watches it took 0.5 % longer than before.

### What isn't equal

- **Bazel does more from scratch:** 2,287 actions, against 496 compiles and 47 build scripts, partly because it builds its own C and C++ runtime libraries. Kiri got the same Clang, linker and libraries ready-made.
- **We turned off the lints** that the project's Bazel setup adds to every build, as `cargo build` has none.
- **Bazel's preparation is not in its times:** with all processors 6 to 8 s in every step with an empty folder, to set up its external repositories from a local copy. With one processor it has its own line above. Cargo's downloaded crates were there too.
- **Kiri's uploads after the build are not in its times with all processors:** 11 to 12 s from scratch, else 0.3 to 3.2 s. With one processor there is a table of its own. Bazel had finished its uploads when the build ended.
- **Bazel fetches only what it needs** for the program, and Kiri every file Cargo expects in its folder: 42 MB against about 540 MB for the same source on one processor.
- **Programs that run during the build,** such as build scripts, are linked with the system's compiler in Kiri and with Clang in Bazel.
- Only the finished program was checked. The project's own tests did not run.

With all processors, every step began with a quiet disk. A rule written down before the first round said when to repeat one: when the disk brought a machine to a standstill for over 3 % of a step, or when other work there used more than one processor. That happened once, on the client's disk in a step of Kiri, and all tools then ran the round again. The times left out are 7.0 s for the same source and 10.8 s for the deep edit in a kept folder.

With one processor, the machine with the workers had other work to do, up to 1.2 of its 24 processors in a step. A round would have been left out above 6, and none was. The first start of the series was given up in its first round, and none of its times are used: another job had overloaded that machine. After that, every round waited until the machine was quiet. The rule for that machine's disk was changed after two trial rounds, when their times were known: as first written, 5 % of a step at a standstill, it would have left out every round of Bazel, whose own first step causes more than that. Now a step is compared with the quietest one of the same tool.

## Four public projects

24 December 2026, development version [`6eb6585`](https://github.com/kschzt/kiri/commit/6eb6585). An x86-64 machine with 24 threads (Core i7-13700T), 62 GB of memory and one disk; Linux, Rust 1.100.1, Cargo's own settings, all processors. Plain Cargo and Kiri took turns, and each build began when the machine was idle. Medians, with the fastest and the slowest round. The store is a folder on the same disk.

| Project | Command | Leaf edit | Deep edit |
|---|---|---|---|
| ripgrep | `build` | `crates/core/main.rs` | `crates/matcher` |
| helix | `build` | `helix-term/src/main.rs` | `helix-stdx` |
| ruff | `build --bin ruff` | `crates/ruff_linter` | `crates/ruff_text_size` |
| bevy | `build --example breakout` | the example itself | `crates/bevy_platform` |

The commits are in [`check-projects.toml`](../scripts/check-projects.toml). Every edit adds one unused function.

### First build, nothing stored

What it costs to fill the store. Three rounds.

| Project | Plain Cargo | Kiri | Kiri, digests known |
|---|---:|---:|---:|
| ripgrep | 4.10 s (4.07–4.15) | 4.32 s (4.31–4.34) | 4.15 s (4.14–4.24) |
| helix | 24.5 s (24.3–24.6) | 25.0 s (24.7–25.2) | 24.7 s (24.5–25.0) |
| ruff | 49.7 s (44.8–54.2) | 46.9 s (46.7–62.2) | 51.7 s (51.6–52.1) |
| bevy | 80.1 s (70.9–82.5) | 79.0 s (73.5–82.9) | 82.1 s (79.7–92.5) |

- **ripgrep and helix take 0.2 to 0.5 s longer,** 6 % and 2 %. In ripgrep we looked closer, in seven rounds: of 0.22 s more, 0.12 s went away when Kiri already knew the toolchain. It reads the compiler and its libraries once on each machine and remembers them. The other 0.1 s comes with every first build. "Digests known" in the table means that Kiri still remembered everything from the same build before.
- **ruff and bevy say nothing in this table.** Plain Cargo alone varied by 21 % and 16 % between its fastest and slowest round: whoever built first after a pause had the cooler processor. So they were measured again, see below.
- **Kiri goes on after the build** to compress and store: 0.4 s in ripgrep, 1.5 to 2 s in helix and ruff, 8 to 17 s in bevy. The next build can start meanwhile.
- **The store** then holds 0.1 GB, 0.8 GB, 0.9 GB and 3.5 GB.

On 30 December 2026 ruff and bevy ran again with version [`2e72d2b8`](https://github.com/kschzt/kiri/commit/2e72d2b8), with 40 seconds of rest before each build and the order turned around every round. Six rounds, digests not known. The differences are medians within a round, with the range that holds the true median with 95 % probability.

| Project | Plain Cargo | Kiri | Kiri minus Cargo | Cargo minus Cargo |
|---|---:|---:|---:|---:|
| ruff | 45.2 s (44.4–45.7) | 45.2 s (44.9–45.6) | +0.04 s (−0.6 to +0.7) | −0.06 s (−0.7 to +0.4) |
| bevy | 70.9 s (70.1–71.5) | 71.9 s (71.6–72.5) | +1.0 s (+0.4 to +1.8) | +0.2 s (−0.5 to +1.4) |

ripgrep and helix were measured with it too, without the rest: +0.16 s (+0.14 to +0.22) in seven rounds and +0.5 s (0 to +0.6) in five.

### Same source, empty target folder

As on a new machine: only the store is there, and Kiri has to read the toolchain again. Three rounds. Every command was restored.

| Project | Plain Cargo | Kiri |
|---|---:|---:|
| ripgrep | 4.10 s (4.07–4.15) | **0.42 s** (0.41–0.45) |
| helix | 24.5 s (24.3–24.6) | **2.07 s** (2.06–2.08) |
| ruff | 49.7 s (44.8–54.2) | **2.20 s** (1.66–3.67) |
| bevy | 80.1 s (70.9–82.5) | **20.9 s** (19.4–21.6) |

In bevy that is almost 10 GB of files, which have to be unpacked and written to the disk.

### An edit, target folder kept

Your daily build. Every build keeps its folder, and Cargo compiles the same crates in each. Measured on 30 December 2026 on the same machine with version [`2e72d2b8`](https://github.com/kschzt/kiri/commit/2e72d2b8), and in the same rounds with the one before these changes, [`1d8003d7`](https://github.com/kschzt/kiri/commit/1d8003d7). The order changed at random. Plain Cargo ran twice in each round: the last column is what this method finds between two things that are the same.

| Project and edit | Rounds | Plain Cargo | Kiri | Kiri minus Cargo | Version before minus Cargo | Cargo minus Cargo |
|---|---:|---:|---:|---:|---:|---:|
| ripgrep, leaf | 21 | 0.311 s (0.298–0.321) | 0.331 s (0.322–0.343) | +20 ms (+17 to +28) | +19 ms (+18 to +28) | +2 ms (−2 to +5) |
| ripgrep, deep | 21 | 0.515 s (0.504–0.558) | 0.540 s (0.521–0.552) | +24 ms (+20 to +28) | +27 ms (+18 to +30) | −3 ms (−9 to +1) |
| helix, leaf | 13 | 1.883 s (1.857–1.905) | 1.888 s (1.869–1.904) | +7 ms (+1 to +18) | +13 ms (+3 to +22) | −2 ms (−17 to +5) |
| helix, deep | 13 | 4.017 s (3.996–4.070) | 4.043 s (4.013–4.112) | +24 ms (+13 to +48) | +59 ms (+38 to +76) | −16 ms (−26 to −1) |
| ruff, leaf | 11 | 4.594 s (4.557–4.615) | 4.642 s (4.615–4.668) | +53 ms (+25 to +62) | +80 ms (+64 to +109) | −14 ms (−26 to +5) |
| ruff, deep | 13 | 6.205 s (6.155–6.842) | 6.308 s (6.237–12.133) | +120 ms (+86 to +143) | +157 ms (+144 to +200) | +12 ms (−23 to +63) |
| bevy, leaf | 9 | 2.845 s (2.817–3.264) | 2.856 s (2.824–2.938) | +35 ms (−56 to +77) | +33 ms (−28 to +43) | −14 ms (−54 to +30) |
| bevy, deep | 7 | 15.0 s (13.9–22.4) | 15.8 s (13.9–17.8) | +1.4 s (−2.2 to +1.9) | +0.4 s (−2.4 to +2.2) | −0.3 s (−2.5 to +2.4) |

The times are medians with the fastest and the slowest round. The differences are medians of the differences within a round, with the range that holds the true median with 95 % probability.

**Here Kiri is slower.** An edit costs 7 to 120 ms more: 6 % in ripgrep, where a build is shortest, about 2 % in ruff and up to 2 % in helix. bevy's rounds differ too much to tell. The first ruff series was run again, because something else had loaded the machine: single builds took up to 15 s. It gave +83 ms for Kiri and +154 ms for the version before.

The deep edits ran once more on 31 December, after these changes were put on top of a newer version, [`d2d24189`](https://github.com/kschzt/kiri/commit/d2d24189), which is "before" here:

| Project, deep edit | Rounds | Kiri minus Cargo | Version before minus Cargo | Cargo minus Cargo |
|---|---:|---:|---:|---:|
| ripgrep | 15 | +24 ms (+8 to +31) | +31 ms (+23 to +44) | +2 ms (−15 to +6) |
| helix | 11 | +68 ms (+23 to +76) | +83 ms (+61 to +102) | −8 ms (−13 to +5) |
| ruff | 9 | +116 ms (+81 to +153) | +204 ms (+117 to +238) | −20 ms (−31 to +17) |

So helix is less certain than one table suggests: 24 ms in one series and 68 ms in the other.

In the deep edit of ruff 15 commands wait for each other. Two things cost time there:

- **What passes before the compiler starts and before Cargo hears of its end,** about 4 ms for each command and more for a large package: to start the wrapper, recognise the command, list the package's files, ask the store about new libraries, and hold the results.
- **What Kiri does beside the compilers.** rustc itself takes up to 1 % longer meanwhile. A trial that only started the compilers through a session, and stored nothing, could not be told from plain Cargo.

The version before decided about each result with up to eight threads. One thread does the same work, and the compilers beside it lose less.

### Nothing changed

| Project | Rounds | Plain Cargo | Kiri | Kiri minus Cargo | Cargo minus Cargo |
|---|---:|---:|---:|---:|---:|
| ripgrep | 15 | 35 ms (28–47) | 35 ms (28–46) | +1 ms (−4 to +5) | −3 ms (−8 to +3) |
| helix | 15 | 82 ms (80–99) | 89 ms (83–97) | +4 ms (+1 to +9) | +3 ms (0 to +6) |
| ruff | 15 | 133 ms (129–152) | 140 ms (134–153) | +7 ms (+5 to +11) | +3 ms (−1 to +4) |
| bevy | 11 | 206 ms (199–436) | 212 ms (206–220) | +6 ms (−8 to +14) | −3 ms (−15 to 0) |

### An edit, empty target folder

As on a new machine, or in a new checkout at the same path, but with a change nobody has built yet. The store holds the build before the edit, with rustc's [incremental state](cache.md#incremental-builds). Three rounds, version [`87fd573`](https://github.com/kschzt/kiri/commit/87fd573), which chooses that state better.

| Project and edit | Plain Cargo | Kiri |
|---|---:|---:|
| ripgrep, leaf | 4.09 s (4.05–4.14) | **0.70 s** (0.70–0.71) |
| ripgrep, deep | 4.08 s (4.07–4.15) | **1.17 s** (1.15–1.17) |
| helix, leaf | 24.3 s (24.3–24.3) | **3.10 s** (3.07–3.69) |
| helix, deep | 24.4 s (24.4–24.4) | **5.79 s** (5.65–5.84) |
| ruff, leaf | 59.1 s (47.7–90.2) | **6.27 s** (6.27–8.31) |
| ruff, deep | 46.9 s (46.9–47.3) | **7.97 s** (7.96–8.94) |
| bevy, leaf | 77.5 s (73.3–81.9) | **13.2 s** (12.5–15.8) |
| bevy, deep | 82.2 s (80.5–107.7) | **63.4 s** (54.7–69.5) |

**bevy's deep edit gains least.** Kiri used 74 s of processor time there, against 776 s with plain Cargo, yet the build took 63 s. The slowest step in the events is loading compiler state. Kiri found it for 44 or 45 commands, one file away from the new source, but it is 6.7 GB. It loaded at about 0.1 GB per second, against 1 GB per second in helix. For the crate `bevy_pbr` alone that took 13 to 28 s, longer than its compile of 7 to 10 s. We think the disk is the limit, but haven't measured that.

**A kept folder is still faster.** Kiri with an empty folder takes 0.4 to 1.8 s longer than plain Cargo with its old folder in ripgrep, helix and ruff, and 10 and 45 s longer in bevy.

In ruff's leaf edit plain Cargo varied so much that only the size of the gain can be trusted.

### Many test programs

25 December 2026. `cargo test --no-run` for the four main packages of tokio (commit `5215cd56`) with all features, on the same machine with Rust 1.94.0: 346 compiles, most of them test programs. The edit adds a line to a function of `tokio` itself, and 259 compiles run again. "Before" is version [`49bf780`](https://github.com/kschzt/kiri/commit/49bf780). Since then Kiri lists the files of a package only after a change to its folders, and reads test programs after the compiles. Medians, with the fastest and the slowest round.

| Build | Threads | Rounds | Plain Cargo | Kiri before | Kiri |
|---|---:|---:|---:|---:|---:|
| Nothing stored, digests known | 24 | 5 | 18.9 s (18.5–20.3) | 20.9 s (19.8–21.8) | 19.8 s (19.1–20.0) |
| Edit, target folder kept | 4 | 3 | 18.3 s (18.2–21.4) | 20.9 s (20.7–21.3) | 19.9 s (19.7–19.9) |
| Edit, target folder kept | 24 | 3 | 7.1 s (7.0–7.1) | 7.0 s (6.6–8.1) | 7.1 s (5.5–7.1) |
| Same source, empty target folder | 4 | 2 and 3 | | 4.6 s (4.3–4.9) | 4.1 s (4.1–4.8) |

**Kiri is still slower here:** by about a second with nothing stored, and by 1.6 s after an edit with four threads, where its work and the compiles share the processors. After the edit it goes on for 0.7 to 1.4 s to compress and store, and for about 3 s with nothing stored before (5 to 12 s in the version before).

### Doctests

25 December 2026. The same four packages of tokio on the same machine, with Rust 1.94.0: 930 doctests, of which 924 compile and are stored. Every run had the same verdicts as plain Cargo. Time of the doctests alone, unless the row says otherwise; medians, three rounds with 24 threads and two with 4 (whole `cargo test`: two).

| Run | 24: Plain Cargo | 24: Kiri | 4: Plain Cargo | 4: Kiri |
|---|---:|---:|---:|---:|
| Same source again | 18.1 s | 11.4 s | 47.6 s | 19.6 s |
| Edit in `tokio`, or in `tokio-util` | 18.0 s | 18.1 s | 47.4 s | 47.4 s |
| First run after that without another edit (one round) | 18.1 s | 20.1 s | 47.4 s | 53.8 s |
| Whole `cargo test`, empty target folder | 61.9 s | 37.3 s | 141.6 s | 56.8 s |

**Kiri is slower once for each version of a library:** in the first run that finds it unchanged, which stores the doctests. That took 2 to 6 s here. After an edit Kiri leaves them to rustdoc, so an edit costs nothing.

## In production

A private Rust workspace, about 10 crates of its own, several hundred builds an hour, on ARM64 Linux machines that mostly start with an empty target folder. Median time of a run, and the time that nine out of ten stay under. Before: 24 hours in December 2026 without Kiri. After: 6 hours with it.

| Run | Before (runs) | After (runs) |
|---|---:|---:|
| `cargo test` by developers | 370 s, 925 s (922) | 130 s, 246 s (686) |
| Full check before a merge | 1,000 s, 1,236 s (18) | 262 s, 339 s (17) |

Not all of this is Kiri. In the same days came a quicker linker, no link-time optimisation for tests, test programs that run at the same time, and for the full check stronger machines and a build folder kept from the build before. The changes that were tested differ too.

Of all compiles, 96 % were restored in developers' test and check runs (1,019 runs) and 88 % in full checks (55 runs). When a crate had to be compiled and asked for compiler state, a store had it in 91 % and 78 %.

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

## Ten public projects on ARM64, everything already built

23 December, before compiler state was stored.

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
- **Tests gain less,** because the tests themselves still run, and this version did not store doctests yet: `cargo test` took 86.1 → 53.5 s in tokio, 96.7 → 24.7 s in bevy and 70.5 → 6.5 s in ruff.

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

Measured with `kiri-re`, an earlier program that is gone. It also ran build scripts on workers and had keys of its own. What `kiri` takes is [below](#what-a-remote-compile-costs-besides-compiling). The `nativelink` executable, about 550 compiler and build-script actions. Every one runs on a worker; the client has one CPU and starts no compiler or linker. Client and server are on the same machine. Three runs each.

| Build | Mean |
|---|---:|
| From scratch, empty store | 102.9 s (98.1–105.7) |
| Nothing changed, empty build folder | 8.1 s |
| One-line edit, empty build folder | 13.5 s |
| One-line edit, existing build folder | 6.7 s |

The build from scratch can't get much faster by adding workers. Its longest chain is 19 actions, each waiting for the one before.

The last three rows use NativeLink's `tcp_nodelay` setting, which the [guide](remote-execution.md) recommends.

### What a remote compile costs besides compiling

`cargo build` of the NativeLink project from empty with Rust 1.100.1, 484 compiles on one worker. The worker, the service and the client share one machine with 32 processors, so there is nothing to gain, and all that is above plain Cargo is cost. One round each.

| | Service on a disk | Service in memory |
|---|---|---|
| Plain Cargo | 46 s | 46 s |
| Kiri without workers | 47 s | |
| With workers | 145 s | 120 s |
| The same, large programs in packed pieces | 120 s | 100 s |

The machine is idle for three quarters of the time in all of them, so what counts is the longest chain of compiles that wait for each other. With the service on a disk and packed programs, its 120 s are:

| Part | Time |
|---|---|
| The compiler | 64 s |
| The worker stores the outputs | 26 s |
| Kiri fetches them | 8 s |
| The worker puts the inputs in place | 6 s |
| All else | 16 s |

Plain Cargo itself takes 59 s if it hears of the metadata of a crate only when the whole compile has ended, as it does here.

The table is from before Kiri sent workers fewer files. A small part of the project, 252 compiles, now stores 7,022 files with the service and not 8,028. With the service in memory that makes little difference: on another machine, with 24 threads, the project took 65.4 and 65.9 s, and 66.6 and 66.5 s before. With the service on a disk it was not measured by itself.

### A small client with workers on another machine

The same project from empty, NativeLink 1.10.3, now with two workers of 12 slots each. They and the service are on a second x86-64 machine in the same local network, and compile everything but the build scripts, which this version ran on the client ([now they run on workers too](#build-scripts-on-workers)). Kiri got no `-j`, so Cargo started 48 commands at once. 25 December 2026, single runs.

| Client | Plain Cargo | With workers | The same, transfer not compressed |
|---|---:|---:|---:|
| One processor | 242 s | **138 s** | 144 s |
| 24 threads | 43–50 s | 95 s | 103 s |
| Received from the service | | 1.13 GB | 3.77 GB |

- **Workers help the small client and slow the strong one down.** With 24 threads of its own, the client needs about 100 s with workers and 43 to 50 s without. Leave `KIRI_REMOTE` off on such a machine.
- The 95 s are from a version of a few hours earlier, with `-j 24`.
- **On one processor the build scripts wait for each other.** The one of `aws-lc-sys` compiles C for 35 s, and the one of `ring` waited 44 s for its [turn](remote-execution.md#how-many-at-once). An earlier version without turns took 108 s with `-j 48`, and 427 s with `-j 1`. Without turns, all of them would compile there at once when the service fails.
- The client itself used 44 s of processor time, against 219 s with plain Cargo.

### Build scripts on workers

Build scripts run on workers too since then. The same project from empty, with a client of one processor and a new store with 24 worker slots on another machine. 30 December 2026, three runs each, medians and ranges. The worker's store had `fast_direction: get`, which [isn't the default](#compared-with-bazel).

| | Scripts on the client | Scripts on workers |
|---|---:|---:|
| Time | 163.8 s (134.1–197.7) | 139.3 s (126.7–245.7) |
| Processor time of the client | 18.3 s | **2.3 s** |
| Compiles on workers | 496 of 496 | 496 of 496 |
| Build scripts on workers | 0 of 47 | **47 of 47** |

- **The times don't show which is faster.** The machine with the workers had other work to do, and more in some runs than in others, and the ranges overlap.
- **The client has almost nothing left to do.** That is what this is for.
- **A script that needs a C compiler is started more than once the first time,** until Kiri knows which files it needs: `aws-lc-sys` four times, most others once.

## With and without the hint

31 December 2026. The [hint](architecture.md#the-hint) fetches what the last build used before its commands ask. Main at [`b08d46bb`](https://github.com/kschzt/kiri/commit/b08d46bb), which has no hint, against the hint on top of that commit (`506902c9`, before it was rebased and merged). Both lack a [later change](https://github.com/kschzt/kiri/commit/13a7f002) that makes restoring quicker on ext4. An x86-64 machine with 24 threads, with nothing else measured at the same time; the versions took turns. Medians, with the fastest and the slowest round.

**A new target folder, a shared store.** With `CI` set, so there is only that store, a NativeLink server on the same machine. A proxy adds the delay. The edit adds a function to a library of nativelink that others use, and to ripgrep's program. nativelink 3 rounds, ripgrep 5.

| | Without the hint | With it |
|---|---:|---:|
| nativelink, same source, near | 2.38 s (2.37–2.39) | **1.92 s** (1.90–1.94) |
| nativelink, same source, 20 ms away | 10.22 s (10.22–10.26) | **2.33 s** (2.28–2.36) |
| nativelink, edit, near | 8.35 s (8.34–8.47) | 8.29 s (8.28–8.34) |
| nativelink, edit, 20 ms away | 18.33 s (18.23–23.42) | **12.77 s** (12.66–12.78) |
| ripgrep, same source, near | 0.42 s (0.41–0.43) | **0.32 s** (0.32–0.33) |
| ripgrep, same source, 20 ms away | 2.22 s (2.19–2.25) | **0.60 s** (0.56–0.67) |
| ripgrep, edit, near | 0.79 s (0.78–0.82) | 0.76 s (0.74–0.77) |
| ripgrep, edit, 20 ms away | 2.71 s (2.68–2.75) | **1.38 s** (1.36–1.41) |

**With debug information, and beside plain Cargo.** 1 January 2027, `-p nativelink --bin nativelink` in the same set-up, three rounds, the line without a limit. Before the hint is `b08d46bb` again, now is [`6e3e5eee`](https://github.com/kschzt/kiri/commit/6e3e5eee). The edit adds a function to `nativelink-util`. With debug information these are Cargo's own settings for development. Without it, build scripts and macros are also optimized, so Cargo takes longer there.

| | Plain Cargo | Before the hint | Now |
|---|---:|---:|---:|
| with debug information, same source, near | 53.5 s (53.3–54.3) | 4.22 s (4.17–4.26) | **3.13 s** (3.12–3.20) |
| same source, 20 ms away | 52.6 s (52.4–52.7) | 15.6 s (15.4–15.8) | **9.8 s** (7.2–10.3) |
| edit, near | 53.6 s (52.8–54.1) | 11.9 s (11.2–13.4) | 11.5 s (10.9–11.8) |
| edit, 20 ms away | 52.1 s (52.1–52.2) | 57.9 s (36.9–58.2) | **32.0 s** (31.6–52.7) |
| without debug information, same source, near | 73.2 s (69.0–73.5) | 2.36 s (2.36–2.39) | **1.90 s** (1.89–1.90) |
| same source, 20 ms away | 71.6 s (67.6–74.0) | 10.1 s (10.1–10.3) | **2.34 s** (2.28–2.43) |
| edit, near | 73.4 s (71.1–76.6) | 8.34 s (8.32–8.52) | 8.23 s (8.21–8.29) |
| edit, 20 ms away | 68.0 s (66.2–68.6) | 18.3 s (18.3–23.2) | **12.5 s** (12.4–12.5) |

With debug information an edit 20 ms away varies most, and one of the three rounds took as long as Cargo. With `CI` set, the build also waits there until its results are stored.

**A new target folder, the local store.** The edit is deep: 10 commands of nativelink and 6 of ripgrep run again. nativelink 5 rounds, ripgrep 9.

| | Without the hint | With it |
|---|---:|---:|
| nativelink, same source | 2.00 s (1.98–2.02) | **1.37 s** (1.35–1.38) |
| nativelink, edit | 8.29 s (8.28–8.31) | 8.25 s (8.19–8.35) |
| ripgrep, same source | 0.30 s (0.28–0.31) | **0.17 s** (0.16–0.19) |
| ripgrep, edit | 1.11 s (1.07–1.13) | 1.07 s (1.06–1.11) |

After these edits the hint had read 564 of 1,975 MB for nothing in nativelink, and 62 of 275 MB in ripgrep. From a server the line carries that too.

**The target folder kept.** The hint does nothing there. The difference is the median of those within a round, with the middle half of them. nativelink 7 rounds, ripgrep 21.

| | Without the hint | With it | Difference |
|---|---:|---:|---:|
| nativelink, nothing changed | 0.197 s (0.191–0.203) | 0.191 s (0.187–0.206) | −6 ms (−9 to 0) |
| nativelink, leaf edit | 1.404 s (1.386–1.434) | 1.416 s (1.399–1.424) | +13 ms (−16 to +24) |
| nativelink, deep edit | 6.433 s (6.404–6.462) | 6.434 s (6.417–6.616) | +3 ms (−2 to +25) |
| ripgrep, nothing changed | 0.027 s (0.025–0.039) | 0.033 s (0.025–0.040) | +1 ms (−5 to +9) |
| ripgrep, leaf edit | 0.371 s (0.359–0.387) | 0.369 s (0.354–0.390) | −3 ms (−10 to +2) |
| ripgrep, deep edit | 0.594 s (0.581–0.623) | 0.588 s (0.563–0.623) | −6 ms (−17 to +1) |

**How much at once.** nativelink from the shared store, the same source again, an earlier version of the hint against [`48e400d9`](https://github.com/kschzt/kiri/commit/48e400d9), three rounds. So it is up to 24 for every project.

| | Next to the store | 20 ms away |
|---|---:|---:|
| Without the hint | 2.42 s (2.41–2.43) | 10.18 s (10.14–10.24) |
| Up to 6 at once | 1.89 s (1.86–1.90) | 3.28 s (3.25–3.30) |
| Up to 12 | **1.87 s** (1.87–1.88) | 2.50 s (2.46–2.50) |
| **Up to 24** | 1.92 s (1.91–1.93) | **2.36 s** (2.24–2.38) |
| Up to 48 | 1.95 s (1.93–1.96) | 2.39 s (2.37–2.40) |

**On a slow line,** ripgrep, 265 MB uncompressed, 20 ms away, three rounds against the same version without it, on another machine with 24 threads that others used too. The edit is in the program, so all libraries are restored.

| | Without the hint | With it |
|---|---:|---:|
| 40 MB/s, same source | 9.2 s (9.2–9.8) | **6.9 s** (6.9–7.0) |
| 40 MB/s, edit | 9.3 s (9.2–9.3) | 9.2 s (8.3–9.5) |
| 10 MB/s, same source | **23.7 s** (20.5–24.1) | 26.9 s (26.8–27.7) |
| 10 MB/s, edit | **22.1 s** (20.8–22.6) | 24.1 s (19.7–24.2) |
| 5 MB/s, same source | 48.9 s (47.1–50.6) | **42.5 s** (40.9–46.0) |
| 5 MB/s, edit | 37.7 s (37.4–43.2) | 38.2 s (33.7–47.4) |

**Here any cache was too slow.** Plain Cargo builds ripgrep on that machine in 4.3 s, less than its files take on the line. At 10 MB/s the hint lost 2 to 3 s. Without it every build gave up the store on the way, because an answer took more than 3 s, and compiled the rest, which was quicker than the line. With the hint three of the six builds kept the store to the end. At 5 MB/s all builds gave it up. [The next section](#a-slow-line-to-the-store) has what changed since.

## Only what is still the same comes early

1 January 2027. After an edit the hint used to fetch also what the edited packages and all above them had made, which nobody asks for any more. Near a store that cost more than it saved: four ripgrep builds at once after an edit took 4.51 s (4.44–4.54) with the hint and 3.87 s (3.85–3.94) without, eight rounds. Now it [leaves those out](architecture.md#the-hint), and begins nothing more while a command fetches something itself.

With `CI` set and a new target folder, from a NativeLink server over a line of 600 MB/s, which all builds share. The versions took turns on an x86-64 machine with 24 threads. Medians, with the fastest and the slowest round. Without the hint is the same code with the hint taken out.

**One build of nativelink,** `-p nativelink --bin nativelink` without debug information, 1,978 MB on the line. The edit is in `nativelink-util`, and 8 commands run again. Seven rounds near, five 20 ms away.

| | Without the hint | With it |
|---|---:|---:|
| same source, near | 3.87 s (3.86–3.88) | **3.42 s** (3.41–3.43) |
| same source, 20 ms away | 3.99 s (3.98–4.04) | **3.47 s** (3.45–3.47) |
| edit, near | 10.13 s (10.05–10.19) | **9.91 s** (9.89–10.00) |
| edit, 20 ms away | 10.37 s (10.25–10.40) | **10.02 s** (9.97–10.06) |

**Four builds of nativelink at once,** near, each with a quarter of the threads. The four receive 7 to 8 GB together. Nine rounds, eight for the edit on a disk.

| | Without the hint | With it |
|---|---:|---:|
| same source, target folders in memory | 13.60 s (13.52–13.97) | **12.19 s** (12.01–12.71) |
| same source, on one disk | 13.84 s (13.49–19.59) | **11.94 s** (11.80–12.68) |
| edit, target folders in memory | 19.69 s (19.55–20.18) | **18.87 s** (18.74–19.00) |
| edit, on one disk | 30.1 s (23.9–35.4) | 25.6 s (21.3–37.0) |

After an edit the disk decides more than the hint. It writes about 390 MB/s, less than the line brings, and while it stalls the compiles stand still: the same one took between 3 and 19 s. With the hint five of the eight rounds were quicker, and three slower.

**ripgrep,** all packages with their tests, then Clippy, without debug information, 275 MB on the line. The edit is in four libraries. Seven to fifteen rounds.

| | Without the hint | With it |
|---|---:|---:|
| same source, near | 0.78 s (0.77–0.79) | **0.67 s** (0.66–0.69) |
| same source, 20 ms away | 0.91 s (0.89–0.93) | **0.70 s** (0.68–0.71) |
| edit, near | 2.43 s (2.40–2.56) | 2.42 s (2.35–2.49) |
| edit, 20 ms away | 2.56 s (2.53–2.63) | 2.48 s (2.43–2.53) |
| four builds at once, same source, near | 2.03 s (1.98–2.10) | **1.87 s** (1.84–1.96) |
| four at once, same source, 20 ms away | 2.21 s (2.18–2.24) | **1.88 s** (1.75–1.96) |
| four at once, edit, near | **3.90 s** (3.87–3.95) | 4.03 s (3.94–4.12) |
| four at once, edit, near, no limit on the line | 3.65 s (3.64–3.71) | 3.71 s (3.60–3.79) |
| four at once, edit, 20 ms away | 3.98 s (3.93–4.03) | 3.89 s (3.86–3.91) |

**What the hint still costs:** with four builds of ripgrep at once near the store after an edit, 0.13 s by the medians of 15 rounds, and the ranges hardly overlap. Without a limit on the line it is 0.06 s, within the spread.

**What came for nothing** was at most 21 kB for each build. A new version of a dependency is not noticed: its old results come once more.

## A slow line to the store

31 December 2026 and 1 January 2027. A command no longer waits for a result that it [makes sooner](architecture.md#the-hint). Before is [`db8bfdd6`](https://github.com/kschzt/kiri/commit/db8bfdd6), with the hint and without this. ripgrep in a new target folder with `CI` set, 265 MB uncompressed from a NativeLink server 20 ms away. x86-64, 24 threads, a machine that others used too. Three to five rounds, the versions in turn, median with the fastest and the slowest. At 5 and 10 MB/s the builds of before and of plain Cargo are from another day than those of now.

**The server in this section did not offer compression.** For a slow line we [recommend to turn it on](shared-store.md), since libraries and programs then need far fewer bytes. Measurements with it follow.

| | Before | Now | Plain Cargo |
|---|---:|---:|---:|
| 5 MB/s, same source | 45.0 s (33.1–47.1) | **7.6 s** (7.3–7.7) | 5.7 s (4.5–6.7) |
| 5 MB/s, edit | 36.1 s (29.4–43.5) | **8.4 s** (8.0–9.1) | 4.8 s (4.3–7.4) |
| 10 MB/s, same source | 27.6 s (26.8–27.8) | **8.2 s** (6.7–12.1) | 4.3 s (4.3–4.6) |
| 10 MB/s, edit | 22.9 s (19.0–24.2) | **7.5 s** (7.3–12.1) | 4.4 s (4.3–7.6) |
| 40 MB/s, same source | 6.9 s (6.9–7.0) | 6.9 s (6.3–7.3) | 4.6 s (4.3–4.8) |
| 40 MB/s, edit | 8.3 s (8.0–8.7) | **7.6 s** (7.4–7.8) | 4.6 s (4.3–4.8) |
| 80 MB/s, same source | 3.7 s (3.6–3.7) | 3.6 s (3.4–3.8) | |

**Kiri still loses to Cargo on a slow line,** by 2 to 4 s up to 40 MB/s. A build begins to fetch before it can know the speed of the line, and every command still asks the store first.

**On a quick line nothing changes.** nativelink (`-p nativelink --bin nativelink`, without debug information) from a server 20 ms away over about 420 MB/s, four rounds: the same source 5.5 s (5.5–5.6) before and 5.5 s (5.5–5.6) now, an edit 16.4 s (16.3–21.9) and 16.3 s (16.2–16.5).

**The time of a compile comes from an earlier build,** which can have run on another machine. The same with all those times wrong, three rounds, a day earlier and before the last two changes to how the hint gives way:

| | Right | Three times too long | A third |
|---|---:|---:|---:|
| 10 MB/s, same source | 6.1 s (5.9–6.8) | 13.3 s (11.1–13.4) | 6.0 s (5.9–6.3) |
| 10 MB/s, edit | 6.8 s (6.6–13.4) | 13.1 s (12.6–13.3) | 6.4 s (6.4–6.7) |
| 40 MB/s, same source | 6.3 s (5.9–7.2) | 6.6 s (6.5–7.3) | 6.4 s (6.4–6.5) |
| 40 MB/s, edit | 7.0 s (6.8–7.5) | 7.4 s (6.8–7.5) | 6.9 s (6.4–6.9) |

Times that are too short cost nothing here, because ripgrep leaves most of the 24 threads idle. A project that keeps them busy would lose by it.

**Without a known time nothing changes:** the build waits for the whole line. That is so if every result came from another request, for example from another folder, or from a version of Kiri without this. A guess from the times that are known would not do: with those of a project's own crates per byte, 47 % of the dependencies' times in ripgrep and 16 % in atuin come out within a factor of two.

**A result that is made here instead costs hardly any other.** A third of the stored results was taken away, and all that needs them still found its own: all 3,158 in ripgrep, b3sum and atuin without incremental compilation, and all but 5 of 3,158 with it. Those 5 are programs, linked from a library of the workspace that came out with other bytes.

**Why a library comes out with other bytes:** in an incremental compile rustc puts a random word into the names of the object files, and the library holds them. On a slow line this happens in every build. ripgrep with all tests and Clippy, the same source at 10 MB/s, had 4 to 13 misses in each of 24 builds, all of them programs and tests. In two of the builds we compared 13 programs each with the store: they were the same, byte for byte. After an edit built on the slow line, the next machine missed 6 commands once. With `CARGO_INCREMENTAL=0` nothing was missed.

**To wait for such libraries is no better.** We tried [`3deb2765`](https://github.com/kschzt/kiri/commit/3deb2765) against a version of it in which every incremental library, proc macro and build script waits for its result. 1 January 2027, 10 MB/s, 20 ms away, without debug information, incremental, the versions in turn. ripgrep as above, seven rounds. nativelink (`-p nativelink --bin nativelink`, the edit in `nativelink-util`), two rounds.

| | Plain Cargo | Kiri, skips them | Kiri, waits for them | Misses, skips | Misses, waits |
|---|---:|---:|---:|---:|---:|
| ripgrep, same source | **7.8 s** (7.8–7.9) | 15.8 s (14.8–19.5) | 17.7 s (15.8–18.7) | 8–13 | 0 |
| ripgrep, edit | **7.7 s** (7.7–7.8) | 25.2 s (24.0–27.5) | 24.6 s (23.0–27.1) | 37–38 | 37 |
| nativelink, same source | 73.2 s (70.2–79.6) | 73.9 s (70.9–76.8) | 84.5 s (83.7–85.2) | 1 | 0 |
| nativelink, edit | **73.5 s** (72.9–78.1) | 138.9 s (138.2–139.7) | not measured | 8 | not measured |

**On this line Kiri loses to Cargo,** except for nativelink with the same source, where both take as long. Plain Cargo ran later the same day, three rounds. Kiri's builds last about as long as their bytes need: ripgrep receives 144 MB, which is 14 of its 16 s. After an edit it sends 86 MB too, and nativelink 839 MB, and with `CI` set the build waits for that at its end. Both directions share the 10 MB/s here. On a line that has as much for each, an edit would cost less. Each command that waits is done sooner than if it ran, but the commands wait for one line and would run on 24 threads.

nativelink's own libraries are large: to wait for them brought 823 instead of 532 MB over the line. So Kiri goes on skipping libraries. Only the run of a build script [always waits](architecture.md#the-hint). Those that were skipped here saved at most 0.15 s each, and one that writes the commit or the time would change all that is built on it.

**To ask whether the store has what was skipped costs nothing we could measure.** ripgrep at 10 MB/s with the questions and without them, eight pairs: 17.7 s (16.2–19.3) and 18.0 s (17.0–18.6) for the same source, 26.2 s (24.3–27.9) and 27.0 s (25.9–28.2) after an edit.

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

## The same files as plain Cargo

`build` with version `87fd573` in the [four public projects](#four-public-projects), without incremental compilation. We built each project twice with plain Cargo and once with Kiri from a filled store, at the same path, and compared every file in the target folder. Then the same after a deep edit. One comparison each.

| Project | Commands restored | Files alike | Files that differ |
|---|---:|---:|---:|
| ripgrep | 63 of 63 | 474 | 0 |
| helix | 325 of 325 | 2,512 | 0 |
| ruff | 416 of 416 | 4,177 | 0 |
| bevy | 557 of 557 | 4,768 | 0 |

One file in ruff, a log that a build script writes, also differs between two plain builds and is left out.

## Measuring it yourself

See [how to measure Kiri](measuring.md).

Results for modes that no longer exist are in the [history of this page](https://github.com/kschzt/kiri/commits/main/docs/results.md).
