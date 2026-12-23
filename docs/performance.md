# Measuring Kiri

[Results](results.md) · [Architecture](architecture.md) · [Testing Kiri](qualification.md)

Measure the time to the same usable result. A cache lookup, a restored binary, an exported workspace and a completed test run are four different finish lines.

Build Kiri and its timed helpers with `--release --locked` before starting the clock. Record their revision, binary size and digest separately from the workload's Cargo profile, which must stay the same across arms. Preparation snapshots and hashes the source, including in `--kiri-control` runs. Debug builds can establish correctness, but do not use their timings to claim release performance or subtract a modeled hashing cost afterward.

## Read a receipt

Kiri emits a `KIRI` JSON record. Interpret the fields together:

| Field | What it tells you |
| --- | --- |
| `outcome` | Whether the operation hit, published, or ran as an uncached control. Publication does not imply passing tests. |
| `prep_ms`, `lookup_ms` | Preparation and lookup costs. A fast lookup can coexist with expensive source hashing. |
| `usable_ms` | Elapsed time to prepared artifacts, before final export or test execution. |
| `total_ms` | Elapsed time through the command's remaining work. Also time the process externally to capture startup and exit. |
| `compiles`, `probes`, `unit_reads` | Evidence about work performed on the restore path. Check these rather than inferring a hit from speed. |
| `payload_bytes`, `manifest_bytes`, `omitted_logical_bytes` | Artifact accounting. Omitted logical size is not measured network savings. |
| `passed` | The current invocation's outcome, not a verdict loaded from storage. |

Don't add elapsed milestones together. A final-only fixture hit should require one index lookup and two object reads (document and executable). That count is specific to the fixture, not a guarantee for every workspace or a count of network RPCs.

### Time a cold runner with a warm cache

Publish the exact revision with a writer, retire it, then start a read-only client with an empty target and no local cache. Time the reader externally through publication of the verified output directory. `usable_ms` is an earlier milestone, not the time at which the caller can use the export. If the caller then runs Cargo, also time the whole sequence through Cargo’s exit; keep restore, freshness checks and test execution separate. Record actual compiler starts, not just Cargo’s unit count.

To evaluate a download optimization, keep the requested output contract fixed. An export that promises individual files must still supply them. If a reader instead installs programs from an archive, count the **distinct blob identities** needed by that operation, not the difference between archive size and installed filesystem size. Check every installed program’s digest, size and mode against the control, including helper binaries. A saving predicted from the manifest is not a measured transfer or wall-time saving. If two client builds use different cache identities, give each its own seed rather than rewriting the old entry.

### Fresh no-run program exports

On a Linux reader's final-key hit, `--no-run --kiri-out` can move a program from invocation-private scratch into unpublished staging. This applies only to a single-link file on the same filesystem; it never consumes a shared CAS file. For a hard-linked source or a cross-filesystem export, Kiri uses an independent clone or streamed copy instead. Kiri still checks the staged program's digest and exact executable mode before publishing the directory. Writer, control and retained-output exports do not use this move path.

To isolate placement and the installed-file digest check, run `cargo test --release --locked --offline --features offline-proof --test offline compare_program_placement -- --exact --ignored --nocapture`. On macOS ARM64 with Rust 1.100.1, three trials per arm with one freshly written 32 MiB file measured 217–222 ms for streamed copy plus verification (64 MiB read, 32 MiB written), versus 99–100 ms for move plus verification (32 MiB read, no payload writes). This is a **component measurement**: it excludes lookup, CAS transfer, publication and test execution. It does not predict whole-command or cross-filesystem savings.

### Measure the requested target, not its neighbors

For a developer editing one app, time `cargo test -p <app> --lib --no-run` from process start until the app test executable is available, then execute a named test and time its fresh verdict separately. For a CI gate, run the workspace command and report both app readiness and time to **all** required artifacts. A target-only invocation can change Cargo's feature graph and compiler metadata: seed each reader with its own matching parent command. Do not compare a target-only reader with a full-workspace stock time.

Record the worker version, actual compiler arguments, optimization level, job budget, effective CPUs, and the state each arm inherits. An empty `target/` plus a parent product store is not an unprimed build; a retained incremental directory is additional state. Time its preparation or transfer separately. Distinguish an installed, digest-verified product from a lookup, a compiler probe, and a local compile. For a latency regression, use Cargo's unit timings to separate waiting for prerequisites, waiting for a slot, and time inside the app's compiler/linker: overlapping unit durations are not additive savings. See the [measured runner comparison](results.md#linux-runner-first-build-after-an-app-edit).

## Four useful comparisons

1. **Plain Cargo:** run once with an empty target and again with that target retained. Use no compiler wrapper. A retained target is the baseline for local no-op work.
2. **Cargo through reclient with remote storage:** specify the action boundary and exactly which files are restored. A whole-build archive is a different experiment from wrapping each compiler invocation.
3. **Kiri with remote storage:** use the same backend and placement as the other networked arm. Publish on a trusted writer, then require a hit on an independent reader with no local build state.
4. **Kiri with local disk storage:** keep the private store, discard build state and start a fresh process. This tests same-host reuse, not network throughput.

Disable remote execution in both networked arms. Pin the source, toolchain, target, features, profile, jobs, hardware and disk. Compare workspace members, target kinds, features, profiles and runnable outputs before ranking times. If one implementation also restores intermediates, report their cost as part of the end-to-end strategy, not as evidence of a slower transport.

## Match the runner, not just Cargo’s job count

`CARGO_BUILD_JOBS=8` limits Cargo’s job budget; it does not make an uncapped 32-vCPU host equivalent to an 8-vCPU host. Record the machine class, effective CPU and memory limits, disk throughput and competing load. For a build-only baseline, use the same source, logical source and target paths, compiler, linker and profile, then compare the program inventory. Time publication, export and fresh tests separately. If the Kiri arm adds remote workers, disclose their capacity and cost rather than describing the arms as equal compute.

For a fresh-runner measurement, start with an empty local target and say **which revision populated the shared cache**. An exact-revision restore and a first build after a parent-only seed answer different questions. Time to a usable export includes its final verification and installation, not just an index hit or an internal “ready” milestone.

## Workloads and reporting

- Separate first publication, identical restore, leaf edit and shared-dependency edit. Include calibration cost for learned units. A fresh client against a populated server isn't cold storage.
- For tests, compare discovered test names and fresh outcomes against Cargo. Include a deliberate failing change. An early failure can make a partial suite look deceptively fast.
- Rotate order, repeat matched restores at least five times, and report sample count, median, range and failures. Record preparation, transfer, validation, export and test boundaries. Mark unavailable counters unknown.
- To isolate transport, fetch the same blobs under comparable conditions and verify their digests. To compare workflows, divide baseline end-to-end wall by Kiri end-to-end wall for equivalent outputs. Label which question the number answers.

## Run a matched four-arm test comparison

[`compare`](../examples/compare.rs) reads sanitized external measurements. It doesn't run Cargo, parse private logs, connect to storage or provision a runner. Its finish line is **the requested tests freshly run to completion**, not a lookup, a build or `--list`. Use one input file per workload and starting state.

1. On a prepared Linux ARM64 runner, pin the source and lockfile, SDK/toolchain, runner class, jobs, flags and versions/configuration of all four clients. Keep a reproducible manifest of these pins, the cache seeding/fallback policy, backend placement and action boundary. For a small workload, `proof fixture NEW_DIR base` creates a dependency-free workspace; use `test --workspace --tests`. Discover harnesses and named tests with unwrapped Cargo first. Check the `fail` fixture separately: the edited assertion must fail on a fresh execution, not replay a pass.
2. Preassign trial numbers. For each, run **all four arms** in rotating order with isolated targets and stores/namespaces. For a restore study, time one seed per cache arm, then use a new reader with an empty target. Reclient and shared Kiri use the same storage placement with remote execution off. Local Kiri uses the private disk store. Cargo starts with the same target state and no wrapper. If measuring retained targets, pin exactly what was retained and charge the priming work; don't substitute empty-target Kiri in a retained-Cargo block. If an arm can't reproduce the state, don't rank it.
3. Time the entire consumer externally with a monotonic clock: start **before** snapshot/preflight/setup, stop after exit, materialization and fresh tests (or terminal miss/failure). Include any fallback/retry in that attempt, not as a second sample. `setup_ms` is the part of `wall_ms` spent in consumer setup; **don't add it twice**. `producer_ms` is disjoint wall time to establish the target/cache state for this trial, including calibration and publication. Use zero only for no producer. Don't reuse one uncharged seed across blocks. Keep every attempt, including early exits.

### Sanitized input

Supply a JSON **array**, one object per `(trial, arm)`. This is a schema sketch, not a measurement; replace the placeholders with observed values. All durations are integer milliseconds. The arm is `cargo`, `kiri-local`, `reclient` or `kiri-shared`.

```jsonc
{
  "trial": 1, "arm": "cargo",
  "case": {"workload": "<study manifest SHA-256>", "revision": "<full source Git OID>",
           "toolchain": "<verified SDK SHA-256>", "target_state": "empty",
           "harnesses": <expected harness launches>, "tests": <expected named results>},
  "setup_ms": <consumer setup>, "producer_ms": <seed>, "wall_ms": <whole consumer>,
  "verdict": "pass", "coverage": {
    "inventory": {"hash": "<SHA-256>", "size": <serialized bytes>},
    "test_results": {"hash": "<SHA-256>", "size": <serialized bytes>},
    "launched": <actual fresh harness launches>, "test_count": <actual named results>
  }, "cache": null
}
```

Derive case fields from **each run**, not by stamping the Cargo identity onto all four. `workload` hashes the exact same sanitized manifest bytes (include the logical command, selected members/targets, edit or parent state and pinned four-arm protocol). Use lowercase hex IDs and `empty` or `retained`. A `pass` requires exit zero, at least one executed, passing test and coverage of the planned suite. Match Kiri's `metrics.inventory`: hash the sorted set of Cargo artifact identities as in [`src/cargo.rs`](../src/cargo.rs), using the same logical `/src` and `/target` paths. Use the proof receipt's `test_count` and `test_results`: `Blob::of` of sorted named harness result lines from **this execution**, not discovery output or cached stdout. `launched` counts fresh processes, not the number of binaries on disk.

| Arm / observation | `cache` projection |
| --- | --- |
| Cargo | `null`. A retained Cargo no-op is not a cache hit. |
| Local or shared Kiri final hit | First use [`proof trial` and `proof compare WRITER READER`](../examples/proof.rs) to verify publication/restore parity within that arm. Use `kind: "hit"` from `metrics.outcome`; copy `role`, `compiles`, `probes`, `unit_reads`, `payload_objects`, `manifest_bytes`, `payload_bytes`, `requested_bytes`. From `metrics.storage` copy `lookup_attempts`, `read_attempts`, `cas_download_bytes`, `cas_upload_bytes`, `rpcs`, and, for shared storage, `write_attempts` and `ac_updates` into `storage`. This comparison requires a full reader payload restore, not retained-output verification. Don't match internal Kiri recipe IDs across different backends/binaries. |
| Kiri reader miss | `{"kind":"reader-cache-miss"}` only for the proof's authenticated `miss` verdict (`metrics.reason == "reader-cache-miss"`), never a transport or validation failure. Use row verdict `miss` if terminal; use `pass` with fresh coverage if the predeclared fallback completed the workload. |
| Reclient | `{"kind":"actions","hits":H,"misses":M,"remote_executions":0}` from invocation-scoped action records. Count verified cache-served outputs and actual lookup misses, not retry RPCs or local target freshness. Mixed hits/misses are normal; **these are action counts, not whole-workload hits**. Missing logs are not zeroes. |

Use row verdict `failed` for any other unsuccessful attempt, including a failed test after a valid restore. For both `miss` and `failed`, omit `coverage`; keep actual wall/setup/producer times and any known cache evidence. If seeding fails before a consumer starts, use `failed`, charge the producer, and record zero consumer wall/setup. `cache: null` on a failed arm means unobserved, not a hit or miss. A successful command without fresh evidence is **invalid**, not a timing sample. Project only the fields above. Keep logs, paths, hostnames, endpoints, keys and retain tokens out of the input. The reducer checks consistency, not the provenance of an external clock or log.

### Generate the report

From the Kiri checkout on the runner, with Rust 1.94.0 and locked crates already installed:

```sh
cargo +1.94.0 test --locked --offline --example compare
cargo +1.94.0 run --locked --offline --example compare < "$STUDY_JSON" > "$REPORT_JSON"
```

`attempted_blocks` includes every submitted quartet. Costs and miss/failure counts cover **all attempts**. `miss_affected_wall_ms` is whole consumer wall for attempts with any observed miss, not time spent looking up keys; like `failed_wall_ms` and `all_setup_ms`, it overlaps `all_consumer_wall_ms`. Only `all_pass_blocks` contribute timings and ratios: each distribution gives `n`, min, median and max (`n: 0` means no comparison). Ratios divide the baseline by the arm **within each trial** before summarizing. `paired_cargo_over_arm` and `paired_reclient_over_arm` use consumer wall including setup. Their `_with_producer` variants charge one producer plus one consumer on both sides. For shared Kiri versus reclient, read the reclient ratios on the `kiri-shared` row directly; dividing two medians loses the pairing. Report both alongside failures and misses; a fast surviving subset isn't the time to deliver every requested result.
