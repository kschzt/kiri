# Remote execution: a separate compiler experiment

[Architecture](architecture.md) · [Cache protocol](cache.md) · [REAPI specification](https://github.com/bazelbuild/remote-apis/blob/main/build/bazel/remote/execution/v2/remote_execution.proto)

Ordinary `cargo kiri` runs builds locally and uses REAPI for storage only. The experimental `kiri-rustc-re` binary requires the `remote-execution` feature, separate operator policy and an explicit trial argument. It runs only the [fixed rustc fixtures](rustc-execution.md); a cache miss does not opt a Cargo build into execution. The separate `kiri-re` binary, [described below](#build-a-cargo-project-on-workers), does run Cargo builds on workers. `offline-proof` disables both live drivers.

## Build a Cargo project on workers

`kiri-re cargo` runs your own Cargo and turns each rustc invocation, including its link, and each build script into one remote action. Nothing falls back to the client: an action that can't run on a worker fails the build. This is a Linux experiment, not part of a release.

```sh
cargo build --locked --release --features remote-execution --bin kiri-re
export KIRI_RE_ENDPOINT=http://127.0.0.1:50051
export KIRI_RE_TOOLCHAIN=/opt/rust              # where every worker has the same Rust toolchain
/path/to/kiri-re cargo build --workspace
```

Products go to `target/kiri-re`. Only executables and other final products are downloaded; libraries and build-script outputs there are placeholders naming objects in remote storage. Don't point plain Cargo at that directory. If the service evicts an object, remove the directory and rebuild.

| Variable | Purpose |
|---|---|
| `KIRI_RE_INSTANCE` | REAPI instance name. Default `main`. |
| `KIRI_RE_SALT` | Separates action-cache entries, for example to measure a cold build. |
| `KIRI_RE_INPUTS` | Colon-separated directories, such as a C toolchain. Each is sent whole with any action that names a path inside it. Don't change them during a build. |

**Repeat builds.** With NativeLink, set `tcp_nodelay: true` on the client-facing HTTP listener. It is off by default, and each small read can then wait about 40 ms for a delayed TCP acknowledgement.

**What an action sees.** Its package directory without `.git`, the outputs of its dependencies, any build-script output directory it is given, and the variables Cargo sets. If rustc's dep-info or a script's `rerun-if-env-changed` says it read another variable you have set, the action runs again with that variable.

**Known limits:**

- Reading files outside the package directory fails. Reading an undeclared environment variable, or `.git`, sees nothing and can silently give a different result from plain Cargo.
- The worker's C compiler, linker, system libraries and Rust toolchain are not part of the action key beyond a `rustc -vV` comparison. Use a separate salt or instance for each worker image.
- Actions contain the absolute checkout, target and Cargo home paths, so clients share results only when those match.
- C code that uses `__FILE__` records a per-action worker path, so native objects can differ between executions.
- Doctests fail: `cargo test` compiles them on the client, against placeholders. Use `--no-run`, `--lib`, `--bins` or `--tests`. Set `CARGO_TARGET_DIR` rather than passing `--target-dir`.
- The connection is unencrypted and unauthenticated. Dependents wait for a whole library, not just its metadata.

Each action's kind, digest, worker, timing and cache status is appended to `target/kiri-re/.kiri/log.jsonl`. To check the path against your own service, run `cargo test --features remote-execution --test remote_cargo -- --ignored` with the two variables above set.

## One compilation first

Start with a single native Rust compilation whose inputs can be enumerated. The worker must provide the pinned toolchain and execution environment, or receive them as declared inputs. A compiler version string is not a complete toolchain identity.

1. Try the ordinary recipe lookup. A valid final hit should need no worker at all.
2. On a miss, resolve concrete dependency outputs. Build a deterministic input directory tree containing source and required artifacts, preserving paths and executable bits.
3. Encode a real REAPI `Command` with arguments, working directory, environment and declared outputs. Bind the command and input root to an `Action` with the required platform properties. Upload missing inputs and descriptors.
4. Call `Execute`. Track the operation name and use `WaitExecution` to resume observation after a disconnect rather than blindly submitting duplicate work. Bound waits and retries.
5. Distinguish a cached action result from a worker execution, a compiler error from an infrastructure error, and either from an invalid output. Check output names, sizes and digests before use.

The recipe index must remain separate from this executable action. Its purpose is to let the client discover a result **before** it knows every concrete input digest.

## Keep intermediate artifacts remote

If `left` and `right` compile remotely and a remote linker needs both libraries, pass their CAS references into the link input tree. The client should not download both libraries just to upload them again. If the link runs locally, those same libraries are real local inputs and must be fetched.

CAS eviction complicates this optimization. If a worker cannot find a required blob, identify the missing digest, recover it from a verified copy or rebuild the responsible dependency, then retry within a bound. Do not treat digest mismatches as routine eviction. A production design must also handle cancellation and avoid repeated recovery loops.

## Offline protocol tests

The tests below drive client code with scripted streams, cache replies and graph events. These are assertions to run on Linux, not observations from a service.

| Suite | Existing controls | Additional check and expected outcome |
| --- | --- | --- |
| [Operation stream](../src/execution/stream/tests.rs) | Idle expiry; named reconnect via `WaitExecution`, never a second `Execute`; lost/refused operations and retry limit; operation/action mismatch; service status, compiler exit, pinned output, structured `MISSING` and wire tags. | `graph_terminal_requires_clean_eof_and_cancellation_drops_the_observer`: with a valid terminal message already consumed, only clean EOF yields the output. A cancelled trailer fails; dropping the client closes its receiver. All three send one `Execute` for the expected action and instance and no `Wait`. |
| [Action cache](../src/execution/cache/tests.rs) | Exact-action hit without submission; real miss versus confirmed eviction; client hit versus server-cached reply; auth and integrity failures are not misses. | `incomplete_or_ambiguous_ac_result_neither_hits_nor_submits`: five invalid output inventories or digests, zero probes and submissions. `read_race_requires_exact_item_and_confirmed_absence`: only per-item NotFound for the expected digest **and** confirmed absence admit one forced submission. A contradictory probe, unrelated error or corruption admits none. The [batch decoder tests](../src/remote.rs) check corrupt bytes themselves. |
| [Graph scheduler](../src/execution/graph/tests.rs) | Action keys bind the worker platform and transitive artifacts; a changed leaf affects only its consumers. The diamond fixture checks bounded scheduling, shared repair, final-only reads, integrity/authorization errors and the eviction budget. | `middle_advances_past_held_shared_and_fatal_error_drops_pending_sibling`: while Shared is held, Leaf finishes and Middle starts. Success needs exactly six compile calls and one final read; a fatal Middle result needs exactly three calls, drops the pending Shared future and never reads the final artifact. These are scheduler calls, not wire RPCs. |

**CI selection.** On public PRs and pushes to `main`, the pinned ARM64 job in [CI](../.github/workflows/ci.yml) runs [the Linux gate](../scripts/check-linux-arm64.sh). Its separate `--features remote-execution --all-targets` test invocation includes these non-ignored library tests. Neither default-only nor `--all-features` is a substitute: `offline-proof` excludes `execution` from the library.

## Compare one workspace test link locally (no worker)

The public [`fail` fixture](../tests/common/fixture.rs) has three crates and no external dependencies. Its `app` library test `sum` expects 8 but `left + right` returns 7. A link without a launch, a compiler error (also exit 101), and a successful zero-test filter are all wrong.

From the repository root on Unix, with the pinned Rust toolchain, a native linker, and Kiri's locked Cargo dependencies cached, run:

```sh
export RUSTUP_TOOLCHAIN="$(rustup show active-toolchain | cut -d' ' -f1)"
cargo test --locked --offline --example proof workspace_harness::tests::synthetic_workspace_link_records_real_local_harness -- --exact
```

This builds a real local harness, constructs synthetic inventory, install and worker records, then checks them against the executable. Fresh plain Cargo in a second temporary workspace and a fresh launch of the installed harness must both report exactly `test sum ... FAILED` and exit 101. The test also checks cache hits, no Execute, a mismatched action, changed executable bytes/mode and a zero-test launch. No SDK image, endpoint, credentials or retained trial files are required.

To inspect the plain Cargo result separately (the last command **should fail**):

```sh
d=$(mktemp -d)
cargo run --locked --offline --example proof -- fixture "$d/ws" fail
cargo test --manifest-path "$d/ws/Cargo.toml" --locked --offline -p app --lib -- --exact sum
```

**What the comparison means.** `proof workspace-harness local-comparison EXPORT INSTALL.json WORKER.json` checks the [record shapes](../examples/proof/workspace_harness.rs) for one link: matching action, operation and output; a claimed uncached Execute and one successful worker start/finish pair; and an inventory-matched Cargo target slot whose bytes and executable mode agree. Success reports `worker_execution_verified: false`. The verifier cannot authenticate either record's origin. It refuses any scope other than `local-comparison`, even for two perfectly matching records. Establishing placement requires independently collected service evidence for that same action, operation and output, not another copy of a client receipt. Neither record establishes the source or SDK identity.

Only run the comparison on a trusted, immutable export of this fixture with a compatible native runtime: it executes the supplied binary under your account, **not** in a sandbox. The reproducible test above generates its own inputs. It does not dispatch a Cargo link, qualify an SDK or measure performance.

## Separate live milestone (not satisfied by offline tests)

On an independently authorized, isolated service, use the [single-action and graph qualification procedure](rustc-execution.md). Match client action digests to server AC reads and worker start/finish records. Require six graph submissions on cold base, zero on warm base and four after changing the leaf. Verify the final outputs against independent compiler controls and confirm from service records that the client downloaded no intermediate libraries. Check worker isolation and that cache-only credentials cannot execute. Keep eviction and cancellation scenarios synthetic; **do not inject faults into a live service**.

A client `Execute` count is not a physical worker count; dropping a client future does not prove a worker stopped. Neither the offline matrix nor a successful fixed-fixture trial establishes general Cargo compatibility, production reliability or a speedup.
