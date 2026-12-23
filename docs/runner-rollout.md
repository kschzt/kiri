# Opt-in edit runner: rollout and rollback

The candidate ports mechanisms from the [45.096 s target-only edit configuration](results.md#linux-runner-first-build-after-an-app-edit), not the slower broad native-cache experiment. The public binary is not the measured binary. In project mode the port has verified ordinary-library reuse; test harnesses still compile locally. Do not assign the benchmark time to a runner image without measuring that image. This is a local-disk, parent-primed development workflow; it does not require installing a system libgit2, modifying Cargo to intercept build scripts, or giving developers cache credentials. The timing is a single Linux x86-64 observation, not an ARM prediction.

If your workspace uses `libgit2-sys`, you can separately [prebuild libgit2 into the runner image](static-libgit2.md). That step is optional and is not part of the measured configuration.

1. **Keep the default unchanged.** Install a pinned release worker in a versioned runner image; the same file is the native tool helper. Verify architecture, digests and tool versions there. Route only opted-in builder edits through the image; clients continue to submit ordinary Cargo requests. Leave workspace gates and other projects untouched.
2. **Isolate state on the host.** Give each project and trust scope its own runner-owned, private product store and stable local incremental directory. Do not mix compiler modes or promote these experimental entries to shared caches. Build a parent once. For the edit, mount its product store read-only, start with an empty ordinary target, and retain only the intended incremental state. Keep disposable outputs separate from both stores.
3. **Check a real edit before selection.** Record the active image and worker digests, verify the reader mount is read-only, verify installed files against the parent manifests, and execute the requested test fresh. Check an input change that must rebuild, an intentional compiler failure, and an unavailable store. Cache setup or lookup failures must not hide a successful compile or mask a genuine compiler error. If a candidate does not preserve the stock result, leave it off. Report priming, time to runnable, and time through the fresh verdict separately.
4. **Roll back new jobs** by disabling the opt-in route or selecting the previous image. Do not require cache deletion or mutate in-flight jobs. Verify an ordinary edit and its fresh verdict on the previous route, and keep the acceptance receipt separate from benchmark results.

## Combined worker

Build `kiri-build-worker` with `--features runner-worker` and give it to Cargo as `RUSTC_WRAPPER`. It is one file with no helper programs. The same environment works for every Rust project; the worker never looks at a crate, package or path name to decide what to do. Run Cargo as usual.

| Variable | Meaning |
|---|---|
| `RUSTC_WRAPPER` | Absolute path of the worker. |
| `RUSTC` | Absolute path of rustc, or of a rustup proxy for it. Libraries need only that the wrapper's first argument is this path, so another wrapper may start the worker as `worker /path/to/rustc ARGUMENTS`. |
| `KIRI_RUNNER_MODE` | `combined` turns the worker on. `off` or empty runs rustc with its arguments untouched. |
| `KIRI_STORE_URL` | Shared store, read and filled by every job that names it: `reapi+unix:///absolute/socket` or `file:///absolute/directory`. |
| `KIRI_STORE_INSTANCE` | REAPI instance name. Default: empty. |
| `KIRI_LOCAL_STORE` | Optional directory on the runner, asked before the shared store and filled from its hits. |
| `KIRI_INCREMENTAL_ROOT` | Writable directory, kept between jobs. |
| `KIRI_HARNESS_OPT0` | `1` compiles the selected test harnesses at opt-level 0. **Default off**: any other value, or none, keeps the level Cargo passed. |

**What it restores.** Ordinary `lib` and `rlib` units, also when `--target` names the host itself, including crates that bundle a static library from a build script. In `cargo check` and Clippy also binaries, tests and examples, because there every unit leaves only metadata and messages; warnings are shown again on every hit. The key holds the compiler, all arguments, the working directory, the contents of every source file and direct dependency, the variables that the sources read, `RUSTC_*` variables, and the static libraries in native search directories. A library that loads a proc macro, directly or through a dependency, is also keyed by the bytes of every such macro, the files of its own package, the files and variables that its build script told Cargo to watch, and the package variables Cargo sets. Units for the host are shared between builds with and without `--target`. Under a workspace wrapper such as `clippy-driver`, the key also holds the contents of the wrapper, the `CLIPPY_*` and package variables, and every `clippy.toml` and `.clippy.toml` from the configured directory up to the root. The compiler part covers the file `RUSTC` names, the `cfg` values it reports, and the toolchain it leads to, so a script or version proxy is treated like any other program. Other variables, such as `RUST_BACKTRACE`, `RUST_TEST_THREADS` or `LANG`, may differ between jobs, and so may the path of an identical `RUSTC`. All other paths are part of the key, so the workspace, target directory and Cargo home must be at the same place in every job. A job that runs on the host with other paths shares nothing with jobs in a container, only with later jobs at its own paths.

**What stays local.** Linked test harnesses, binaries, proc macros, build scripts, incremental units, and units for a `--target` other than the host. A Clippy unit whose arguments or sources name the lint group `clippy::cargo` or one of its lints, because those read the manifests of other packages. Libraries whose inputs mention an assembler include or a verbatim native library also stay local.

**Which harnesses are selected.** Units compiled with `--test` in a package that this Cargo command asked for, which Cargo marks with `CARGO_PRIMARY_PACKAGE`. With `-p` that is one package; with `--workspace`, or at the root of a virtual workspace, it is every member. Each harness, including each integration test, gets its own state directory under `KIRI_INCREMENTAL_ROOT`, and a second one if both opt levels are used. A harness whose own sources contain an assembler include is compiled without state, because rustc does not notice when such a file changes; the first run after adding one compiles it twice. Nothing deletes old directories; remove the root when no job is running to reclaim space. The worker adds the state to these harnesses itself, so leave `build.incremental` off: with it on, workspace libraries are incremental and cannot be stored.

**Opt-level switch.** Set `KIRI_HARNESS_OPT0=1` per job, for edit loops only. Gate and release jobs leave it unset. The two levels never share incremental state, harnesses are never stored, and stored libraries keep the profile's level. The worker also records the switch and the mode in the harness depfile, so Cargo rebuilds the harness when either changes on a retained target. A harness that was built without the worker has no such record: start with an empty target when first turning the worker on.

**Publishing.** Compiler messages reach Cargo as they appear, so dependents start as early as in a plain build. A compiled library is uploaded by a background process after Cargo has moved on. If the machine goes away first, that library is simply missing next time. Stored files contain the values that `env!` and `option_env!` read, so give secrets to programs at run time.

**Scratch.** The worker keeps file digests and per-run markers in `$TMPDIR/kiri-runner-UID`. Deleting it costs only hashing time.

**Failures.** An entry is written only after all its files are stored, and every file is checked when read, so an interrupted upload is a miss. A library whose sources change while it compiles is not published. A store that is missing, silent or damaged means a local compile. A store that does not answer is skipped for the rest of that Cargo run. The worker prints one `kiri:` line per Cargo run with the first reason. Compiler errors, exit codes and test verdicts are Cargo's and rustc's own.

**Known limits.** A proc macro can read a file outside the package, a hidden file or any variable, without telling rustc or a build script. Cargo misses such a change too, but a shared store can also reuse an expansion made elsewhere with other values. "The files of its own package" leaves out hidden entries, nested packages, `*.md`, the top-level `tests`, `benches` and `examples`, except for a checked test or binary, and directories marked with `CACHEDIR.TAG`, as Cargo marks its target directories; any other file there causes a recompile when it changes. A `RUSTC` script that changes its behaviour because of something other than its own text, without changing the `cfg` values it reports, is not noticed. The list of loaded proc macros comes from `rustc -Zls=root`, which the writer runs after each compile. Output it does not recognise means the unit is not published. The assembler check is a search for `.incbin` and `.include`, in any letter case, in the unit's own sources and in dependency metadata, so a directive assembled from pieces, for example with `concat!`, is not noticed. For a test harness only its own sources are searched.

To check a build, run `python3 -I tests/controls/combined_runner.py WORKER SDK_BIN [reapi+unix:///SOCKET INSTANCE]` on Linux. It fails if nothing is restored. Run it for every toolchain you deploy.

The stable-incremental-only worker and the private product-cache candidate are separate configurations. A successful smoke test of the former does not authorize or qualify the latter. In particular, digest verification is not proof that compiler depfiles list arbitrary proc-macro or assembler inputs.

## Project mode

From the directory containing the project's `Cargo.toml`, with a worker built using `--features isolated-depfile-experiment`:

```sh
kiri-build-worker --project-run writer "$PWD/store" -- cargo test
kiri-build-worker --project-run reader "$PWD/store" -- cargo test
```

The store must already exist inside the project as a canonical absolute path, owned by the build user with mode 0700. Do not set `KIRI_STORE_URL`, `KIRI_ISOLATED_DEPFILE_STORE` or a Cargo compiler wrapper; the worker sets what it needs. If any of these conditions is not met, the worker prints one `kiri:` line with the reason and runs plain Cargo. Set `RUSTC` to the absolute compiler path. Keep the environment, project path and arguments the same between runs, because they are part of the lookup.

Set `KIRI_NATIVE_METRICS` to a file path and look for `descriptor_published` from the writer and `descriptor_hit` from the reader. Neither passing tests nor Cargo's `Compiling` lines show whether anything was restored. Reuse works on x86-64 and ARM64 Linux and has been checked with Rust 1.94.0 and 1.100.1. The [README example](../README.md#try-a-restore-on-linux-experimental) is a complete run.
