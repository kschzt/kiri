# Opt-in edit runner: rollout and rollback

The candidate ports mechanisms from the [45.096 s target-only edit configuration](results.md#linux-runner-first-build-after-an-app-edit), not the slower broad native-cache experiment. The public binary is not the measured binary. In project mode the port has verified ordinary-library reuse; test harnesses still compile locally. Do not assign the benchmark time to a runner image without measuring that image. This is a local-disk, parent-primed development workflow; it does not require installing a system libgit2, modifying Cargo to intercept build scripts, or giving developers cache credentials. The timing is a single Linux x86-64 observation, not an ARM prediction.

If your workspace uses `libgit2-sys`, you can separately [prebuild libgit2 into the runner image](static-libgit2.md). That step is optional and is not part of the measured configuration.

1. **Keep the default unchanged.** Install a pinned release worker and native tool helpers in a versioned runner image. Verify architecture, digests and tool versions there. Route only opted-in builder edits through the image; clients continue to submit ordinary Cargo requests. Leave workspace gates and other projects untouched.
2. **Isolate state on the host.** Give each project and trust scope its own runner-owned, private product store and stable local incremental directory. Do not mix compiler modes or promote these experimental entries to shared caches. Build a parent once. For the edit, mount its product store read-only, start with an empty ordinary target, and retain only the intended incremental state. Keep disposable outputs separate from both stores.
3. **Check a real edit before selection.** Record the active image and worker digests, verify the reader mount is read-only, verify installed files against the parent manifests, and execute the requested test fresh. Check an input change that must rebuild, an intentional compiler failure, and an unavailable store. Cache setup or lookup failures must not hide a successful compile or mask a genuine compiler error. If a candidate does not preserve the stock result, leave it off. Report priming, time to runnable, and time through the fresh verdict separately.
4. **Roll back new jobs** by disabling the opt-in route or selecting the previous image. Do not require cache deletion or mutate in-flight jobs. Verify an ordinary edit and its fresh verdict on the previous route, and keep the acceptance receipt separate from benchmark results.

The stable-incremental-only worker and the private product-cache candidate are separate configurations. A successful smoke test of the former does not authorize or qualify the latter. In particular, digest verification is not proof that compiler depfiles list arbitrary proc-macro or assembler inputs.

## Project mode

From the directory containing the project's `Cargo.toml`, with a worker built using `--features isolated-depfile-experiment`:

```sh
kiri-build-worker --project-run writer "$PWD/store" -- cargo test
kiri-build-worker --project-run reader "$PWD/store" -- cargo test
```

The store must already exist inside the project as a canonical absolute path, owned by the build user with mode 0700. Do not set `KIRI_STORE_URL`, `KIRI_ISOLATED_DEPFILE_STORE` or a Cargo compiler wrapper; the worker sets what it needs. If any of these conditions is not met, the worker runs plain Cargo **without a message**. Set `RUSTC` to the absolute compiler path. Keep the environment, project path and arguments the same between runs, because they are part of the lookup.

Set `KIRI_NATIVE_METRICS` to a file path and look for `descriptor_published` from the writer and `descriptor_hit` from the reader. Neither passing tests nor Cargo's `Compiling` lines show whether anything was restored. Reuse requires x86-64 Linux and has been checked with Rust 1.94.0; with 1.100.1 the libraries compile locally. The [README example](../README.md#try-a-restore-on-x86-64-linux-experimental) is a complete run.
