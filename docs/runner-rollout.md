# The worker

`kiri build` needs none of this page: it sets the worker up by itself. Use the worker directly when something else starts Cargo, such as a CI system you can't change. Every compile is then looked up on its own; there is no session and no lookup for the whole request.

This page is also the reference for what is restored, what the keys cover and what they can't see. If your workspace uses `libgit2-sys`, you can separately [prebuild libgit2](static-libgit2.md); that is optional.

## Set it up

Build `kiri-build-worker` with `--features runner-worker` and give it to Cargo as `RUSTC_WRAPPER`. It is one file with no helper programs. The same environment works for every Rust project; the worker never looks at a crate, package or path name to decide what to do. Run Cargo as usual.

| Variable | Meaning |
|---|---|
| `RUSTC_WRAPPER` | Absolute path of the worker. |
| `RUSTC` | Absolute path of rustc, or of a rustup proxy for it. |
| `KIRI` | `off` runs rustc with its arguments untouched. Not needed otherwise. |
| `KIRI_STORE_URL` | Shared store, read and filled by every job that names it: `grpc://host:port`, `grpcs://host:port` (encrypted, checked against the certificates the machine trusts), `reapi+unix:///absolute/socket` or `file:///absolute/directory`. |
| `KIRI_STORE_INSTANCE` | REAPI instance name. Default: empty. |
| `KIRI_LOCAL_STORE` | Optional directory on the runner, asked before the shared store and filled from its hits. |
| `KIRI_INCREMENTAL_ROOT` | Writable directory, kept between jobs. |

**What it restores.** Ordinary `lib` and `rlib` units built for the host with dep-info, metadata and link output, including crates that bundle a static library from a build script. The key holds the compiler, all arguments, the working directory, the contents of every source file and direct dependency, the variables that the sources read, `RUSTC_*` variables, and the static libraries in native search directories. A library that loads a proc macro, directly or through a dependency, is also keyed by the bytes of every such macro, the files of its own package, the files and variables that its build script told Cargo to watch, and the package variables Cargo sets. The compiler part covers the file `RUSTC` names, the `cfg` values it reports, and the toolchain it leads to, so a script or version proxy is treated like any other program. Other variables, such as `RUST_BACKTRACE`, `RUST_TEST_THREADS` or `LANG`, may differ between jobs, and so may the path of an identical `RUSTC`. All other paths are part of the key, so the workspace, target directory and Cargo home must be at the same place in every job.

**Proc macros, build scripts and other programs.** Compiled proc macros, build-script programs and ordinary binaries are restored too. Their key also covers the link: the contents of the linker driver, of the linkers it can find and of the toolchain's own, plus every file the linker read. The worker gets that list by asking for the linker's dependency file, which does not change the linked output. It includes the C runtime objects, libc, native static and shared libraries, version scripts and every Rust library. Current GNU ld and LLD can write such a list. With a linker that cannot, or one started without a compiler driver, these units compile as usual and are not stored.

**Build script runs.** What a build script printed and its `OUT_DIR` are restored too, so a bundled C library is not compiled again on a new runner. Cargo starts these programs itself, so after compiling one the worker puts a short `/bin/sh` launcher in its place and the program beside it, as `NAME.program`. The launcher starts the worker, which asks the stores and runs the program when they have no answer. With `KIRI=off`, or the worker's file gone, the launcher just runs the program, so a target directory stays usable. This also covers `cargo check` and Clippy.

The key holds the program, the compiler, the working directory, `OUT_DIR`, the variables Cargo sets for scripts, `PATH`, and the variables that C compilers and pkg-config read. It also holds what the script declared: the contents of `rerun-if-changed` files and directories and the values of `rerun-if-env-changed` variables, or all files of the package when it declares nothing. Files that another script's `DEP_*` metadata points at are included. The C toolchain is represented by the usual tools on `PATH` (compiler, assembler, linker, archiver, pkg-config, CMake and a few more), those that variables such as `CC` name, and the list of installed packages. A new runner image therefore runs scripts once more. Like Cargo, the worker takes files under `registry` and `git` in the Cargo home as unchanging.

A run is not stored in these cases, each of which could give a wrong build later:

- It failed, or a file it declares does not exist. Cargo runs a script every time in the second case, and some scripts rely on that.
- It wrote new contents into its own package, or told Cargo about a path in the target directory that is neither in its `OUT_DIR` nor where another script's metadata points. Only `OUT_DIR` is restored.
- `OUT_DIR` held files of an earlier run, or an input changed during the run.

**What always runs.** Commands behind a compiler wrapper of the project's own, `--target` builds for another platform, and anything whose inputs Kiri can't determine. They run as plain Cargo would run them.

**Which harnesses are selected.** Units compiled with `--test` in a package that this Cargo command asked for, which Cargo marks with `CARGO_PRIMARY_PACKAGE`. With `-p` that is one package; with `--workspace`, or at the root of a virtual workspace, it is every member. Each harness, including each integration test, gets its own state directory under `KIRI_INCREMENTAL_ROOT`. A harness whose own sources contain an assembler include is compiled without state, because rustc does not notice when such a file changes; the first run after adding one compiles it twice. Nothing deletes old directories; remove the root when no job is running to reclaim space. The worker adds the state to these harnesses itself, so leave `build.incremental` off: with it on, workspace libraries are incremental and cannot be stored.

**Faster test edits.** To compile the tests of the package you are editing without optimization, say so to Cargo, for example with `[profile.test.package.NAME]` and `opt-level = 0` in its configuration. Kiri keeps whatever level Cargo passes.

**Publishing.** Compiler messages reach Cargo as they appear, so dependents start as early as in a plain build. A compiled library or a script's result is uploaded by a background process after Cargo has moved on. If the machine goes away first, it is simply missing next time. Stored files contain the values that `env!` and `option_env!` read, and whatever build scripts printed or left in `OUT_DIR`, so give secrets to programs at run time.

**Scratch.** The worker keeps file digests and per-run markers in `$TMPDIR/kiri-runner-UID`. Deleting it costs only hashing time.

**Failures.** An entry is written only after all its files are stored, and every file is checked when read, so an interrupted upload is a miss. A library whose sources change while it compiles is not published. A store that is missing, silent or damaged means a local compile. A store that does not answer is skipped for the rest of that Cargo run. The worker prints one `kiri:` line per Cargo run with the first reason. Compiler errors, exit codes and test verdicts are Cargo's and rustc's own.

**Known limits of script reuse.** A build script that reads something it does not declare can be replayed with an old result: a file elsewhere, the output of `git`, the clock, the network, a variable of its own. Cargo has the same limit on a kept target directory, but a plain build in an empty one runs the script again. Declare such inputs with `rerun-if-changed` or `rerun-if-env-changed`. A file written outside `OUT_DIR` and the package, such as a shared library copied next to the final program, is not restored, and not noticed unless the script prints its path. A script that must always run can declare a `rerun-if-changed` file that does not exist, which Cargo honours too. Of a C compiler installed by hand, only the program on `PATH` is compared, not the parts it starts. A script that takes a few milliseconds can cost more to restore than to run.

**Known limits.** A linker driver that is itself a script is keyed by its own text, so a change in something else it reads is not noticed. Other files that linker arguments ask for, such as a map file, are not restored. A proc macro can read a file outside the package, a hidden file or any variable, without telling rustc or a build script. Cargo misses such a change too, but a shared store can also reuse an expansion made elsewhere with other values. "The files of its own package" leaves out hidden entries, nested packages, `*.md`, the top-level `tests`, `benches` and `examples`, and directories marked with `CACHEDIR.TAG`, as Cargo marks its target directories; any other file there causes a recompile when it changes. A `RUSTC` script that changes its behaviour because of something other than its own text, without changing the `cfg` values it reports, is not noticed. The list of loaded proc macros comes from `rustc -Zls=root`, which the writer runs after each compile. Output it does not recognise means the unit is not published. Assembler directives such as `.incbin` read files that rustc doesn't report. A crate whose sources mention them is keyed like one that uses macros, by the files of its package and its `OUT_DIR`; a file elsewhere isn't noticed, and neither is a directive put together from pieces, for example with `concat!`.

To check a build, run `python3 -I tests/controls/combined_runner.py WORKER SDK_BIN [reapi+unix:///SOCKET INSTANCE]` and `python3 -I tests/controls/host_links.py WORKER SDK_BIN` on Linux. They fail if nothing is restored. Run them for every toolchain you deploy. `tests/controls/script_runs.py` does the same for build script runs; add `--public DIRECTORY` to try crates that compile C and see the time of each script.
