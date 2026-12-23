# Kiri roadmap

The first 1.0 milestone is an ordinary edit: start with only the parent revision cached and an empty target, reuse verified unchanged compiler outputs, rebuild affected units, and reach the same fresh test verdict as plain Cargo. Measure time through that verdict against both clean Cargo and a retained target. Cross-compilation is a post-1.0 goal.

A second 1.0 release criterion is a **substantial, repeatable wall-time win over stock Bazel** on representative Rust workspace builds using NativeLink, at matched worker capacity. The engineering target is **2× as fast** (at most half Bazel’s time to the same usable artifact); this is a target, not a result. Report cold, exact-revision restore into an empty runner, and parent-only edit separately. Match the requested products, compiler configuration and correctness checks, disclose all local work, and keep plain Cargo as an independent control. Neither a favorable single-product pilot nor the existing unmatched whole-workspace times clear this gate.

## Compatibility today

| Workflow | Public client | Limit |
| --- | --- | --- |
| Build Kiri and run regular tests | Linux ARM64 and x86-64, pinned Rust and minimum 1.94 | CI on Apple Silicon and Windows x64 checks only the packaged `local` command. SDK qualification is separate. |
| Local builds | [`cargo kiri local`](docs/checkout.md) | Keeps a private Cargo target directory; it is not an artifact cache. The `--cargo-owned` workspace mode does not run on x86-64 Linux. |
| Restore from a local store | The [experimental worker](README.md), or the `offline-proof` test build | Neither is for shared or production results. `offline-proof` also requires a manually prepared [SDK](docs/sdk.md) and sandbox. |
| Workspace `build`, `check`, `test` | Selected requests on configured runners | Uses a configured snapshot, not live checkout edits. Full workspace test parity remains open. |
| Per-unit reuse | Experimental `--kiri-units` | Restricted native `test --lib` with selected library dependencies. |
| Shared cache | Native REAPI storage client | The [results](docs/results.md) include trials with Buildbarn and NativeLink storage on configured Linux ARM64 runners. Repeatable performance still needs proof. |
| Distributed compilation | Fixed [compiler experiment](docs/rustc-execution.md) only | Offline tests don't demonstrate worker execution. The workspace trials in the [results](docs/results.md#remote-execution-which-actions-ran-on-workers) used experimental clients, not the public one. |

See the [benchmarks](docs/results.md) for what was measured, including unpublished prototypes and failed comparisons.

## Next milestones

1. **Use an ordinary checkout.** Include uncommitted edits. Keep host-local results separate from trusted shared artifacts. Make the SDK reproducible from user-controlled inputs.
2. **Explain each decision.** Show whether a request hit, missed or bypassed the cache, what was fetched and which work ran. Distinguish an unknown cause from a known changed input.
3. **Reuse more after edits.** Qualify one dependency chain end to end: publish a parent, start the edited reader with an empty target, and show that a downstream compiler uses the restored product. A changed input or feature must miss and match clean Cargo. For `--extern` and `-L` inputs, the key and compiler must see the same files, directory membership and absent paths. A read-only view over backing files that another build can change is not sufficient. Keep the action local until those inputs can be bounded.
4. **Reduce local I/O.** Avoid reading and copying verified outputs twice. Preserve independent exports and detect corruption even when timestamps match. Compare with a retained Cargo target.
5. **Qualify shared builds.** Demonstrate independent read-only restores, then [remote execution](docs/remote-execution.md) on workers that verify the requested environment. Test eviction and failure as well as hits.

For ways to help, see [Contributing](CONTRIBUTING.md).
