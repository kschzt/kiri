# Kiri benchmarks

| Your starting state | What to use as the baseline | What the measurements say |
|---|---|---|
| Editing locally with an intact `target/` | Retained Cargo, not a clean rebuild | On ripgrep, plain Cargo reached the same verdict 0.4–0.7 s sooner on edits. Kiri avoided no additional compilations. |
| Cold CI: no target, no build results | Plain Cargo with an empty target | On NativeLink’s 14 `error_tests`, uncached Kiri added 1.8 s on the parent and 1.5 s on the edit (median paired overhead). Budget publication separately if seeding readers. |
| Fresh reader, **same revision** already published | Clean Cargo for a rebuild; independent Kiri reader for a restore | Kiri restored NativeLink’s test programs in 9.3 s with zero compiles. Fresh execution took **another 43.9 s**. On ripgrep, restore **and** fresh execution took 1.51 s. |
| Fresh runner **after an edit**, only parent published | Clean Cargo on the edit; retained Cargo is local-loop context | NativeLink rebuilt all 717 units. On ripgrep, the release-build reader restored a different parent `regex-syntax` variant for each suite. Both reader times were close to clean Cargo in one trial; retaining a target was faster for both. |

These are workload results, not release-wide speed ratios. The storage trials below compiled locally; only the [remote execution trials](#remote-execution-which-actions-ran-on-workers) placed compiler work on workers.

## Linux runner: first build after an app edit

These are single observations from an application-layer edit in a private Rust workspace, using native x86-64 Linux, Rust/Cargo 1.94.0, four pinned cores, four Cargo jobs and a local disk store. No compiler ran remotely. The requested target matters: a developer asking for one library test harness does not need every workspace target. The two tables use **different Cargo commands and different matched parents**; compare within each table.

| Target-only edit (`cargo test -p <app> --lib --no-run`) | App runnable | Through fresh named test |
|---|---:|---:|
| Stock Cargo, empty target, incremental off | 234.916 s | 234.933 s |
| Parent-primed reader, Rust library products | 49.330 s | 49.347 s |
| Parent-primed reader, also reusing native objects and archives | **45.096 s** | **45.115 s** |
| Parent-primed reader, broader native command coverage | 51.161 s | 51.182 s |

Each reader began with an empty ordinary target, read-only parent products and the app’s incremental state retained at a stable local path. Parent priming is outside the timer; the edited harness still compiled and linked. Stock had neither parent products nor incremental state. The best time is for this fixture, not a comparison with warm stock Cargo or a deployed runner.

Broader coverage restored 202 of 206 objects and all eight archive operations for one native dependency. Its build script still ran and took 16.46 s instead of 10.83 s. The app became runnable **6.065 s later**, despite all 301 output files matching in bytes and modes.

A separate whole-script experiment took **240.401 s** to runnable versus **85.592 s** with the hook disabled in the same patched Cargo. Neither build script was restored: both ran. The enabled reader also missed four Rust library products that the disabled reader restored. The **154.809 s** difference therefore includes recompilation, not just hook overhead; neither time measures successful whole-script replay.

| Full workspace requested (`cargo test --workspace --no-run`) | App runnable | All workspace artifacts |
|---|---:|---:|
| Stock cold parent, incremental off | 520.604 s | 851.866 s |
| Experimental Kiri cold parent | 693.896 s | 906.131 s |
| Stock app edit, empty target, incremental off | 489.641 s | 857.035 s |
| Experimental Kiri app edit, empty target, read-only parent, warm app incremental state | **324.809 s** | **454.709 s** |

The workspace reader restored 134 libraries and 29 test harnesses (460 installed files verified); 18 harnesses rebuilt. The named test ran fresh and passed in 2.292 ms; this was not a run of the full test suite. Copying 586.5 MB of app incremental state locally took another 0.197 s outside the reader clock. The cold writer was slower than stock. These trials used private development builds, not the public CLI defaults or a released network service. The [runner port](../README.md#optional-linux-runner-worker) is opt-in. In particular, digest verification cannot detect an omitted input: a proc macro or assembler can read a file the compiler depfile never names. Do not share experimental entries as production results.

## What can an empty runner reuse after an edit?

**An unchanged dependency can survive an application edit even when the final build key misses.** In one Linux ARM64 development fixture (Rust/Cargo 1.100.1, private disk store, no remote execution), the parent built a small application and `cfg-if` 1.0.5. We changed the application but left its test expectation unchanged. The reader started with an empty target and only the read-only parent store.

| | Parent writer | First edited reader |
|---|---|---|
| Compiler work | Compiled `cfg-if` and the app | Verified and restored the parent’s `cfg-if` products; compiled only the app |
| Fresh `parent_value` test | Passed | Failed with exit 101, as it did under clean Cargo |

The reader read 15,271 bytes from local storage, uploaded nothing and made no network calls. This proves reuse of one real compiler output set, not a network-cache speedup or general registry coverage. The release-build ripgrep comparison below measures whether avoiding additional compilations shortened the wait for fresh tests. Prefer retained Cargo as the baseline when a developer already has a warm target.

To exercise the planner’s parent-only edit cases without an SDK or a server, run `cargo test --locked --test edit_reuse_simulation`. The [test](../tests/edit_reuse_simulation.rs) models products as bytes, including edits that cancel out in the final output. It checks which units are retained, not just the final verdict. It is not a real compiler restore, a worker execution, or a wall-time benchmark. For the separate public fixture that links and runs a real local harness, see [the RE guide](remote-execution.md#compare-one-workspace-test-link-locally-no-worker).

## ripgrep: local edits and empty runners

### With a parent-primed target

Each edit started with its own checkout and parent-primed target. Kiri used `local --cargo-owned`: Cargo still decided which units were fresh. Times include running the tests, not priming the target. One run per cell, Linux ARM64, 2026-12-14.

| Change | Kiri local | Retained Cargo | Clean Cargo | Compiler calls: Kiri / retained / clean |
|---|---:|---:|---:|---:|
| No edit | 1.4 s | 0.9 s | — | 0 / 0 / — |
| CLI edit, expected failure | 3.0 s | 2.3 s | 14.0 s | 2 / 2 / 64 |
| CLI edit and updated expectation | 2.9 s | 2.5 s | 13.8 s | 2 / 2 / 64 |
| Library edit | 3.9 s | 3.5 s | 13.8 s | 4 / 4 / 64 |

All 603 named outcomes matched plain Cargo. Only `feature::f1404_nothing_searched_warning` failed in the deliberate red case. The observed `rg` output matched in every arm. **Kiri added 0.4–0.7 s on edits and removed no compilations relative to retained Cargo.** The initial unedited builds took 14.5 s for Kiri and 13.4 s for Cargo (64 compiler calls each).

### First edit with only the parent on private disk

After a CLI warning edit on ripgrep `3e85c6c1`, a release build of Kiri `45c9fce1` ran the same two suites with and without reuse of `regex-syntax` (Linux ARM64, Rust 1.100.1, dev profile, three jobs). Each arm seeded its own private disk store on the parent. The edited reader started with an empty target. A declined both `regex-syntax` variants; B verified and installed the distinct parent variant for each suite. Both arms also installed `cfg-if` for integration.

| Edited suite | Arm | Kiri reader | Clean Cargo control (`--kiri-control`) | Plain Cargo, retained target | Reader installs | Parent-store bytes read |
|---|---|---:|---:|---:|---:|---:|
| `ripgrep` integration (386 cases) | A | 14.58 s / 61 | 14.22 s / 62 | 3.68 s / 2 | 1 | 15,419 |
| | B | 13.38 s / 60 | 13.96 s / 62 | 3.58 s / 2 | 2 | 19,487,708 |
| `ignore` library (217 cases) | A | 5.09 s / 17 | 5.29 s / 17 | 0.07 s / 0 | 0 | 0 |
| | B | 5.00 s / 16 | 5.07 s / 17 | 0.07 s / 0 | 1 | 12,367,789 |

Times are **child-command wall through fresh tests / compiler calls**, one observation per cell. They exclude parent priming, gate setup and separate CLI checks. The integration reader and clean counts include four capability probes. The readers uploaded nothing and made no RPCs. B’s additional installs also cost the writer storage: parent publication grew from 75.4 to 94.8 MB for integration and from 29.7 to 42.1 MB for `ignore`.

All 603 named outcomes matched across readers and both Cargo controls in A and B. Only `feature::f1404_nothing_searched_warning` failed, as intended. The edited `rg` returned exit 2, empty stdout and byte-identical warning stderr; its `--type-list` and `-t rust` search outputs matched too. **B avoided one additional compile per suite.** Its reader finished close to clean Cargo and well behind retained Cargo on both suites. One A/B observation does not establish a repeatable wall-time gain.

**Historical debug comparison (`9eee0a9f`), not an A/B baseline.** The first verified parent install on ripgrep was `cfg-if` for integration (61 calls versus 62 clean); `ignore` installed nothing (17 calls in both). Reader / clean / retained walls were 35.42 / 31.86 / 3.59 s for integration and 14.23 / 12.35 / 0.072 s for `ignore`. Those are debug-driver measurements, not release timings.

### Earlier shared-storage trial: two-suite totals

The shared-cache trial used unmodified ripgrep `3e85c6c1`, Kiri `59532193` and Buildbarn storage without execution workers. The writer and read-only reader had separate identities. Each row measures the same pair of Cargo requests: the 386-case `ripgrep` integration suite and 217-case `ignore` library suite. One observation per cell; wall time includes fresh tests. Counts are compiler calls for the pair, not unique crates.

Publishing the parent took **13.4 s**, 79 compiler calls and 105 MB uploaded. An independent empty reader then fetched 105 MB and ran the same 603 cases in **1.51 s**, with no compiler calls or probes. The server recorded two successful action lookups, reads only, and no writes from that run.

| Change | Kiri writer, only parent cached | Clean Cargo | Retained Cargo | Empty reader **after the edit was published** |
|---|---:|---:|---:|---:|
| CLI edit, expected failure | 12.7 s / 79 | 13.2 s / 64 | 3.3 s / 2 | 1.56 s / 0 |
| CLI edit and updated expectation | 13.4 s / 79 | 13.0 s / 64 | 3.3 s / 2 | 1.50 s / 0 |
| Library edit | 13.2 s / 79 | 12.9 s / 64 | 5.4 s / 4 | 1.52 s / 0 |

Each edit got a separate cache seeded with the parent only. Each initial reader lookup missed both final keys in 0.12 s. Even the CLI-only edit rebuilt all 17 compiler actions for the `ignore` test request. The last column is an **identical-revision restore**, not reuse across edits. Named verdicts matched in every arm, including the deliberate failure on the reader. An initial retained-Cargo control used archive timestamps that made an edit appear older than its build; it was discarded and repeated with real in-place edits. A separate disk-only verification passed all 603 cases and refused an active Cargo configuration; it is not counted as a network hit.

The result persisted in follow-ups (one observation per cell; same named verdicts). With the explicit native target refused, green/red edits took 11.69/11.63 s for Kiri, 11.32/11.37 s clean and 3.03/3.11 s retained. With that target admitted, neither edit had an eligible source unit: 11.24 s each, versus 10.96/11.08 s clean and 2.94/2.95 s retained. Compiler calls stayed at 79/64/2 in both comparisons. None of the nine candidate libraries qualified; no unit lookup occurred in the admitted-target trial.

**Would fetching just the unchanged `ignore` test be worthwhile?** With matching compiler arguments, environment and sandbox paths, the parent and CLI edit produced the same 29,744,512-byte executable and dep-info; all 217 cases passed fresh. Compiling that final unit with its dependencies ready took **1.62 s**. Four warm-store observations put connection, fetch, digest verification and installation together at **0.162–0.235 s** (logical payload bytes; compressed wire bytes unknown). But preparing the isolated compiler replay took **3.38 s**, and verifying it by tracing took **3.32 s**. Adding a file at a previously absent linker lookup changed the observed inputs without changing the executable. Comparing output bytes alone would have missed it. No parent restore was admitted. An earlier 2.22 s compile produced a different, 31.5 MB executable with incremental compilation and an explicit linker; it is not the matching control.

## Serde and BLAKE3: do edits invalidate the right outputs?

### Serde: does a proc-macro edit invalidate its consumers?

On Serde `0233d417` and Kiri `4e59f958`, Linux ARM64, Rust 1.100.1, the three arms used the same generated lockfile. Each edit had its own parent-primed target; the clean arm started empty. One run per cell, 2026-12-14. Times include fresh tests; parent priming (6.8–7.5 s) is separate.

| Edit | Kiri Cargo-owned | Retained Cargo | Clean Cargo | Compiler calls: Kiri / retained / clean |
|---|---:|---:|---:|---:|
| Change field `a` to serialize as `a_v2` in the derive | 3.2 s | 3.6 s | 7.5 s | 23 / 23 / 57 |
| Add a test expecting a new field name, without changing the derive | 0.4 s | 0.2 s | 7.2 s | 1 / 1 / 58 |
| Update the derive to satisfy that test | 3.1 s | 2.8 s | 7.2 s | 24 / 24 / 58 |

All three arms failed the same two existing cases on the first edit and the same new case on the second. Default Cargo fail-fast stopped those runs early. After the fix, all three reported 405 passed and one ignored. Kiri rebuilt the same units as retained Cargo: evidence of correct local Cargo freshness, not shared-cache acceleration.

### BLAKE3: a native C edit on ARM64

Kiri `bcd3f015` ran unmodified BLAKE3 `3d2992d47ca4` in Cargo-owned local mode with its WASI runner configuration intact (Rust 1.100.1, GCC 13.3.0, 16 jobs, 2026-12-14). Both Kiri and clean Cargo built the NEON C archive, confirmed by its `blake3_hash_many_neon` symbol. All 41 parent tests passed. Changing the rotation constants in `c/blake3_neon.c` produced the same five named failures in both arms. Reverting that file restored all 41 passes under Kiri.

The retained Kiri edit took 1.3 s with one rustc invocation; clean Cargo took 6.3 s with 63. These starting states differ: this is evidence of Cargo correctly tracking a native input, not a Kiri speedup over warm Cargo or a shared-cache hit. One run per case. The default local mode still refuses this configuration; the qualified command is `cargo kiri local --cargo-owned "$cache" test -p blake3 --lib --verbose`.

## NativeLink: local compilation

### Cold CI: `error_tests`

How long does each local workflow take to build and run the same 14 tests? On NativeLink `f22e642f`, we ran stock Bazel, plain Cargo and Kiri `809bb149` with its result cache disabled (`--kiri-control`). Each arm built the parent, then a revision that changed the transport-error predicate in `nativelink-error/src/lib.rs`. **Both builds started empty**: the edited build had neither a retained target nor a cache seeded by the parent.

| Local workflow | Parent, seconds | Edited revision, seconds |
|---|---:|---:|
| Stock Bazel | 230.2 (187.1–286.8) | 235.6 (189.4–253.2) |
| Plain Cargo | 24.8 (24.3–25.8) | 25.1 (24.4–25.5) |
| Kiri, uncached Cargo control | 26.6 (26.2–27.3) | 26.7 (26.1–27.3) |

Times are median (min–max), from client start through the final fresh verdict. Six repeats used all six orderings of the three workflows on one ARM64 `c8g.4xlarge`, 16 jobs, with prefetched dependencies, network disabled and the OS page cache dropped before every cell. Each Bazel output base and Cargo target started empty. Bazel’s install base was pre-extracted, its server started cold, and it could not reuse test results. All 36 cells passed the same 14 named cases. An earlier attempt with an incompletely cleaned output directory was discarded.

**What did Kiri itself cost?** Against plain Cargo on the same SDK and profile, Kiri’s median *within-repeat* overhead was **+1.8 s on the parent and +1.5 s on the edit**. It did not accelerate either cold build. Both Cargo arms selected `-p nativelink-error --test error_tests --profile bazelref`; the trial profile inherited `dev` with `opt-level=0`, `debug=0`, `strip="none"` and `incremental=false`.

**Why not quote a Kiri-to-Bazel speedup?** Bazel 9.3.1 built `//nativelink-error:integration_tests/error_tests_test` under the stock project configuration: **1,983 of its 2,519 spawns per cell were native C/C++ compilations**, including its hermetic runtimes. It also ran rustfmt and Clippy. Bazel used Rust 1.92.0, clang/lld 22.1.8, glibc 2.28 stubs and optimized host tools. The Cargo arms used Rust 1.97.1, GCC 14.2, GNU ld 2.44, glibc 2.41 and unoptimized host tools; selected `tokio` and `hyper-util` features also differed. These are times for two ways of delivering the same test verdict, **not** identical compiler workloads, remote execution, or a full-workspace comparison.

### Cold build: full workspace

A cold `cargo kiri build --workspace --tests --profile smol --kiri-out "$fresh_export"` completed in **198.1 s** on Linux ARM64 (`c8g.4xlarge`, 16 jobs; `fresh_export` names a new absolute path). This was a development build of Kiri, not a released binary, driving NativeLink `f22e642f` with Cargo/rustc 1.97.1, lockfile `8a734d2b`, and workload SDK `a32ea5f6`. The SDK includes 575 locked registry packages and the locked Git dependency `ginepro`. The offline-proof client started with an empty private disk cache and recorded 717 local compiler calls, 704 Cargo units, 11 probes, one final-key miss, zero unit reads and 179 payload objects (1.52 GB). **No tests were launched and no remote worker was used.** The 351.9 s Bazel seed in the storage comparison below is not a matched baseline: different targets, code generation, and cache transport. There is no paired cold-build or edited-build speed ratio yet.

## NativeLink: storage without remote execution

### Same revision versus parent-only storage (`f22e642f`)

| Stage | Wall | Work observed |
|---|---:|---|
| Seed the empty server | 211.9 s | 717 compilations; 1.52 GB published |
| Restore on an independent reader | 9.3 s | 0 compilations; 1.52 GB exported |
| Execute the restored programs with nextest | 43.9 s | 2,042 passed, 11 skipped; no Cargo or compiler invocation |

These are **stage times**, not a claim that the suite finished in 9.3 s. The reader used an adapter derived from native Cargo metadata, the matching SDK runtime libraries, and writable package working directories. Kiri’s own sandboxed launcher did **not** finish the suite at this revision: a test tried to download MongoDB. The results above cover the nextest suite, not Azurite setup, doctests or schema export.

**Bazel context, not a speed ratio:** Bazel 9.3.1 took 351.9 s to seed `build //...` and 66.5 s to restore it into a fresh output base (3,022 cache-served actions). Its fresh test run passed all 2,027 named cases shared with the Cargo control; three Cargo-only programs accounted for the other 15 passing cases. Bazel built a broader set of products with different profile and lint settings. Its edited builds kept a local output base. Both tools used NativeLink for storage, not remote execution.

After a comment was appended to `src/bin/nativelink.rs`, the workspace’s final cache key missed. The compile-capable client spent **209.0 s building and publishing**, with 717 compiler calls and no intermediate reuse. Time through the fresh nextest verdict was **253.4 s**; all 2,042 cases passed, with 11 skipped. The parent seed cost 211.9 s separately. One observation, 2026-12-14. This is the workload to repeat when judging cross-revision improvements.

### Full workspace on v1.10.0 (`852ef395`)

On [NativeLink `852ef395`](https://github.com/TraceMachina/nativelink/tree/852ef395), changing one file in `nativelink-error` cost Kiri all **695 local compiler calls** again. The parent’s whole-build cache entry missed, and the writer uploaded about **5.8 GB**. Without an edit, the entry hit, but Kiri still fetched about **5.86 GB** in the nominally retained arm. The driver preserved a directory Kiri did not use: ordinary Kiri invocations had fresh scratch and no retained export or receipt. This was not a measurement of verified local Kiri reuse. Bazel transferred nothing with its own outputs retained.

| Starting state | Bazel build phase, seconds | Kiri build phase, seconds |
|---|---:|---:|
| Cold stores and outputs | 236.3 (226.9–258.6) | 155.9 (155.3–170.2) |
| Edited source, only parent cached, empty outputs | 78.9 (78.4–81.0), **failed rustfmt** | 155.3 (155.2–169.1) |
| Unchanged source, empty outputs | 39.4 (39.3–39.8) | 29.2 (29.1–30.8) |
| Unchanged source, Bazel outputs retained; no Kiri export retained | 2.3 (2.3–2.4) | 29.2 (29.1–31.1) |

Times are medians (min–max) of three alternating repeats on the same ARM64 `c8g.4xlarge`, 16 jobs, with separate cache instances on NativeLink 1.9.5. These are **build-phase measurements, not times to a passing verdict**. Both arms had prefetched dependency archives; the Cargo toolchain SDK was also prebuilt. No RE arm was measured on this storage-only pin.

Bazel 9.3.1 built `//...` (215 targets, including hermetic LLVM/glibc and rustfmt/Clippy checks), then ran `test //... --nocache_test_results`. Kiri `809bb149` ran `cargo kiri test --workspace --tests --profile bazelref` (686 Cargo units, 158 harnesses) with an added profile: opt-level 0, no debuginfo, no stripping, no incremental compilation. The default development profile ran out of memory while linking. The requested outputs and checks differ, so the two columns are **not a client speed ratio**.

Neither workflow delivered a full green test suite. Bazel’s edited build failed its formatting check in all three repeats; only 44, 92 and 111 of 163 test targets ran. In full Bazel runs the MongoDB test timed out every time and the namespace test failed twice in nine runs. Kiri stopped at its first failing harness because the sandbox lacked system CA certificates (22 passed, one failed, one ignored); this Kiri revision refused `--no-fail-fast`. Separately, an independent Kiri reader restored just `error_tests` and passed all 14 cases in 0.70 s with zero compiles; there was no corresponding Bazel cell for that subset.

## Local disk: restoring versus rebuilding

On an unchanged ten-member workspace, Kiri restored 4.84 GB substantially faster than rebuilding, but **a retained Cargo target was faster still**. Five alternating repetitions, Linux ARM64, three jobs, a new store per repetition, 2026-12-13. These are command times for a historical, unpublished build, not current-release test-suite timings.

| `build --workspace --all-targets` | Median | Range |
|---|---:|---:|
| Cargo, empty target | 424.477 s | 422.138–431.184 s |
| Cargo, retained target | 0.392 s | 0.391–0.394 s |
| Kiri, cold build and publication | 480.009 s | 473.038–491.655 s |
| Kiri, restore into empty destination | 31.691 s | 28.132–32.245 s |

The four output inventories matched in every repetition. These timings do not measure changed-source reuse, network transfer or fresh test execution.

### Does restoring a unit pay for itself?

On an empty-target fixture, Kiri restored one unchanged library and compiled three units instead of four; the seeded build still took 9.83 s versus 8.70 s clean. Editing the library rebuilt all four and preserved the deliberate failure. In a multi-file fixture an earlier implementation refused `0002` (four calls, no hit). Preserving the actual compiler output modes allowed one library restore under either mask, but both builds still lost on wall time:

| File-creation mask | Edited build, parent cached | Edited build, clean control |
|---|---:|---:|
| `0002` | 10.098 s | 8.757 s |
| `0022` | 10.088 s | 8.751 s |

Each cell is one build on Linux ARM64 with Rust 1.94.0 and an empty target directory. These times exclude the separately launched test programs. Under both masks, a corrupt cache entry caused a clean rebuild; editing the library itself also rebuilt all four units and its failing test stayed red. This was not a network-cache, retained-Cargo or ripgrep comparison.

## Remote execution: which actions ran on workers?

**What you can reproduce today:** the public [remote execution guide](remote-execution.md) describes the supported experiment. The workspace measurements below used experimental clients. A verified shared-cache download, a compiler command replayed locally in an isolated SDK, and an uncached worker execution are three different results. For a workspace test link, require a worker execution record, a verified fetch of the executable Cargo requested, and a fresh named test from that executable. A library compiled remotely and linked locally proves the library compile, not the test link.

On NativeLink `f22e642f`, two successful cold builds used the **same six-slot worker capacity and SDK image**, with fresh stores for each. These are build times, not times to a test verdict:

| Requested build | Elapsed | Placement |
|---|---:|---|
| Bazel `build //...` | 731.7 s | 3,022 remote actions, 2,760 internal operations, zero local spawns |
| Experimental Kiri: `build --workspace --lib --bins --tests --profile smol` | 424.6 s | 171 verified remote compiler results, 551 local compilations, zero cache hits |

Bazel used the documented non-Nix Rust toolchain selection: 213 of 215 targets built; two examples were platform-incompatible, not failed. Its critical path was 313.9 s. Dependency fetch (20.9 s) and earlier toolchain downloads were outside the timed interval. The core Rust 1.97.1 compiler and standard library matched. **The requested outputs did not:** Bazel built HTML documentation, generated protocol sources and 12 doctest targets, as well as native runtimes. Its build configured lint and format aspects but did not request their check output groups. Kiri built Cargo libraries, binaries and test harnesses, without the documentation phase. The two walls do not establish a like-for-like speedup.

**Adding native Cargo checks and docs.** A separate cold run on the same six-slot image measured one continuous **600.2 s** from the start of the Kiri build through HTML generation. All four requested phases passed; no tests were launched:

| Phase | Wall | Work observed |
|---|---:|---|
| Kiri workspace build | 461.19 s | 252 verified remote compilations, 470 local; none of the workspace crates compiled remotely |
| Clippy | 90.88 s | 354 checks and 117 compilations, all local; 65 flags from the Bazel configuration plus package lints |
| `cargo fmt --all --check` | 1.21 s | Local, clean, using the pinned nightly formatter |
| HTML documentation | 46.95 s | 13 packages documented locally, 78 checks and 9 compilations |

Clippy and `cargo doc` did not reuse Kiri’s 1.5 GB build export. That repeated work was observed; how much time sharing outputs could save was **not measured**. Clippy and formatting were additional work in the Cargo sequence: Bazel’s stock build did not request those output groups. Adding the build and HTML phase times gives **508.14 s**, but HTML ran after lint, so this is not a measured cold build-plus-docs wall.

**Build, HTML and doctests, without lint or formatting.** One cold observation measured 707.30 s from build start through doctest exit: 487.01 s for the Kiri workspace build, 77.16 s for Cargo HTML across 13 packages and 143.14 s for one joint Cargo doctest command across 12 packages. All three commands exited zero. Of 722 compiler invocations, 252 ran remotely and 470 locally; none of the 179 workspace units ran remotely. There were no cache hits. Selecting the packages together resolved the compile failure seen with `nativelink-metric` in isolation, but Cargo discovered **zero doctests**. This is not a time to passing snippets or to a fresh integration-test verdict.

**How much work could run remotely?** The 252/722 figure measures actual worker execution, not eligibility. To compare coverage with stock Bazel, match Rust products by source, target role, host or target platform, features and effective compiler settings. For each match, record the planner’s decision (eligible, refused with a reason, or unknown) separately from a worker execution or cache hit. Bazel’s 3,022 remote actions include other kinds of work; they are not the denominator for Kiri’s compiler invocations.

For wall time, distinguish two questions: what each tool delivers with its stock settings, and what happens with matched compiler settings and resources. Time through the same verified output. Report cold builds, empty runners with an exact-revision cache, and parent-only edits separately. The 731.7 s and 707.30 s observations above do not establish a matched speed advantage.

The commands below record the scope that was measured. The first one cannot be run with the public client: the public client does not have `--kiri-cold-remote` and rejects it. On the pinned NativeLink checkout and Rust 1.97.1, the scope calls for cold build state, offline dependencies, a fresh `CARGO_TARGET_DIR` and an unused absolute `export_dir`, with the phases in this order and no reset of Cargo’s target between HTML and doctests:

```bash
packages=(-p nativelink-macro -p nativelink-metric-macro-derive -p nativelink-metric
          -p nativelink-error -p nativelink-config -p nativelink-redis-tester
          -p nativelink-util -p nativelink-store -p nativelink-worker
          -p nativelink-scheduler -p nativelink-service -p nativelink-sim)
cargo kiri build --workspace --lib --bins --tests --profile smol \
  --kiri-control --kiri-cold-remote --kiri-out "$export_dir"
cargo doc --locked --offline --profile smol --no-deps "${packages[@]}" -p nativelink-proto
cargo test --locked --offline --profile smol --doc "${packages[@]}"
```

**Protocol bindings match.** At NativeLink `f22e642f2a416d091888955525edbabc9e8e4513`, `nativelink-proto/update_protos.py` prepends a 641-byte license comment to each generated package when copying it into `genproto/`; it copies `lib.rs` unchanged. Removing exactly that prefix from each checked-in `*.pb.rs` reproduces the size **and SHA-256 of all 18** raw Bazel outputs in the retained Build Event Protocol (BEP) log. `lib.rs` matches without modification. No newline, whitespace or Rust syntax normalization was needed. The [proof tool](../scripts/check-nativelink-protos.py) needs only Python and the [pinned public checkout](https://github.com/TraceMachina/nativelink/tree/f22e642f2a416d091888955525edbabc9e8e4513) to reconstruct the candidate inventory: `python3 -I scripts/check-nativelink-protos.py CHECKOUT` prints `f9b0c3f82a52c697f0aca32758fea890d53595d140c86e1af3526376119e829b`. This source-only fingerprint is not a build receipt. Pass a local JSON-lines BEP as a second argument to verify every candidate against the recorded build. Both library definitions consume the checked-in bindings: Bazel’s `rust_library` selects `genproto/*.rs` and Cargo’s library root is `genproto/lib.rs`. Regenerating the raw files was additional Bazel build work, not a different protocol API compiled by the two arms.

**What can be compared:** both workflows built Rust artifacts and produced HTML; neither wall isolates just that deliverable. For a test verdict the finish line is the same named cases freshly run, not successful construction of a test target. Bazel’s 12 `RustdocTest` actions invoked `rustdoc --test` once per crate, but their target files are replay executables. The wrapper can succeed when a child fails. To compare even the narrower doctest verdict, the missing artifacts are the recorded child exit status and rustdoc case list/results (including an explicit zero count) for each of those 12 actions from the timed build. Cargo’s zero discovered snippets are known; Bazel’s count and outcomes are not. Resolving protocol content does not turn 707.30 s versus 731.7 s into a matched speed comparison.

- **Fixed Rust graph:** the experimental Kiri driver built five libraries and a final object on NativeLink. Worker records showed six starts cold, none on an identical repeat, and four after changing a shared leaf (two unchanged actions hit). A separate minimal `no_std` action emitted the same 1,064-byte object as the local control. These are compiler actions, not a Cargo workspace build.
- **NativeLink `error_tests`:** Bazel ran 2,519 remote actions with no local fallback on one 32-slot worker; the observation was 131 s and all 14 cases passed fresh. Kiri has **no equivalent remote result**. Two clean local builds with the same seed produced 471 identical artifacts and the same executable; all 14 cases passed. The final compiler action alone had 704 files totaling 1,305,812,741 bytes, with a largest file of 151,933,806 bytes, above the driver's original 512 MiB action and 128 MiB file limits. Streaming transport tests or a local link with prebuilt dependencies are not an end-to-end remote build.
- **A real Cargo dependency edge:** a network-isolated local control rebuilt `prost` and passed its 511,428-byte `.rmeta` (not its `.rlib`) to `prost_types`. All six declared outputs—dep-info, metadata and link archive for each crate—matched the reference build. This demonstrates local output parity, not two worker executions or a speedup.

For a head-to-head comparison, start both tools from source on the same target, toolchain, backend and worker capacity. Measure cold builds, edits with empty local targets and only the parent cached, and edits with retained local targets separately. Run the same named tests fresh and report compiler placement and fallback alongside time to verdict. A final link timed against a full dependency build would answer a different question.

## What to measure for 1.0

Repeat the four starting states above on the release candidate. Predeclare an acceptable local overhead in milliseconds and the minimum end-to-end gain for any acceleration claim. Pin the checkout, edit, lockfile, toolchain, flags, jobs and runner. Prime each retained target or cache independently; report its cost. Rotate arm order across at least five paired trials per state. Check matching artifacts or fresh named outcomes, including a deliberate failure. Keep misses, fallbacks and failed attempts; don't rank incomplete or unmatched work.

Report one row per workload and starting state:

| Revision + command | Target/store state + baseline | Finish line + parity evidence | Attempts / matched | Producer wall | Consumer wall by arm (median, min–max) | Paired delta or ratio | Compiles, bytes, misses, failures | Decision vs threshold |
|---|---|---|---|---|---|---|---|---|
| … | … | … | … | … | … | … | … | … |

Use external wall through exit, not lookup time. Report both consumer-only and seed-plus-consumer costs; mark unknown counters unknown. For a four-arm fresh-test study, use the [sanitized trial schema and offline report command](performance.md#run-a-matched-four-arm-test-comparison).

## Reproduction notes

- **ripgrep:** [workload `3e85c6c1`](https://github.com/BurntSushi/ripgrep/tree/3e85c6c148fdce38a99ceeb9d2780dc7b03b4a4f), [Kiri `4e59f958`](https://github.com/kschzt/kiri/tree/4e59f958), Rust 1.100.1, Linux ARM64 `c8g.4xlarge`, 16 jobs, dev profile, default features, locked offline dependencies. Keep the original `.cargo/config.toml` and lock. Run `test -p ripgrep --test integration` and `test -p ignore --lib` (386 + 217 cases). For each edit, prime a separate target on the parent. Change the CLI warning alone for the red case; update its expectation for the green case. For the library edit, add `*.rs.in` to the Rust file type and verify `rg -t rust` matches `x.rs.in`. Compare named verdicts and CLI output, not merely exit status.
- **NativeLink:** [workload `f22e642`](https://github.com/TraceMachina/nativelink/tree/f22e642f2a416d091888955525edbabc9e8e4513), [Kiri `f3f06c8`](https://github.com/kschzt/kiri/tree/f3f06c8e9131e2643306c2799a24cb7dea36e884), Rust 1.97.1, Linux ARM64 `c8g.4xlarge`, 16 jobs, `smol` profile, `RUSTFLAGS=-Dwarnings`, stock nextest 0.9.152. Use an empty server for the writer’s `build --workspace --tests --profile smol --kiri-out`, then an empty target for the reader. For the edit, retain only the parent cache and append `// cross-arm benchmark application edit (comment only)` to the application source. Run nextest freshly with `--no-fail-fast`. This was a Linux adaptation of the upstream Windows Cargo workflow. The historical adapter and SDK are not packaged with this page; these are workload notes, not a one-command reproduction.

See [measurement methodology](performance.md) for what to hold constant in a comparison, [qualification](qualification.md) for correctness checks, and [remote execution](rustc-execution.md) for the separate worker trials. Cache hits, avoided compiler calls and elapsed time are different measures; we report a speedup only for matched work and the same finish line.
