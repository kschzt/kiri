# Kiri benchmarks

Older versions of this page also measured modes that no longer exist; see the Git history.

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

## Remote execution: which actions ran on workers?

These measurements used experimental clients, not `kiri-re`.

On NativeLink `f22e642f`, two successful cold builds used the **same six-slot worker capacity and SDK image**, with fresh stores for each. These are build times, not times to a test verdict:

| Requested build | Elapsed | Placement |
|---|---:|---|
| Bazel `build //...` | 731.7 s | 3,022 remote actions, 2,760 internal operations, zero local spawns |
| Experimental Kiri: `build --workspace --lib --bins --tests --profile smol` | 424.6 s | 171 verified remote compiler results, 551 local compilations, zero cache hits |

Bazel used the documented non-Nix Rust toolchain selection: 213 of 215 targets built; two examples were platform-incompatible, not failed. Its critical path was 313.9 s. Dependency fetch (20.9 s) and earlier toolchain downloads were outside the timed interval. The core Rust 1.97.1 compiler and standard library matched. **The requested outputs did not:** Bazel built HTML documentation, generated protocol sources and 12 doctest targets, as well as native runtimes. Its build configured lint and format aspects but did not request their check output groups. Kiri built Cargo libraries, binaries and test harnesses, without the documentation phase. The two walls do not establish a like-for-like speedup.
