# Build session refactor plan

**Decision:** Cargo owns Rust build semantics. Kiri owns the session from the requested output to the fresh verdict: verified artifacts, tool placement, consumer handoff and accounting. Deliver one integrated engine, not another experimental mode per package. This is a plan, not a description of shipped behavior. See the [intended architecture](architecture.md#intended-architecture-avoid-the-action-first).

Prefer the workspace-selected, unmodified Cargo. A parent Kiri session can coordinate tool requests without embedding Cargo. Evaluate a pinned Cargo `Executor` only as a comparison: adopt it only if it solves a demonstrated missing hook that stock Cargo cannot provide with equivalent correctness and end-to-end performance.

On a public Cargo 1.94 fixture, `RUSTC_WRAPPER` supplied an unchanged dependency to ordinary `cargo test` without launching its compiler. Changing the dependency forced a compile and the expected named failure (Cargo exit 101). Both harness executables matched their unwrapped controls. The internal `Executor` offers earlier notice and typed unit context, but neither was necessary for this handoff. This fixture establishes hook feasibility, not general cache eligibility or real-workload speed.

## Integration status

The single-Cargo mechanism has been demonstrated on native x86_64. The repository now includes both CLI entry points, the stock-Cargo adapter, supervised publication, and a Linux target view that binds verified outputs to the paths Cargo consumers actually open. Direct local delegation does not authorize publication. A supervised writer verifies the outputs before signalling readiness and waits for successful Cargo completion before admitting the result to the cache.

The remaining distinction is deployment: a host-injected development job and an independently authorized installed CLI are different qualification targets. The latter must pass the real parent-only edit, changed-input controls and full-session cancellation before rollout. See [session qualification](qualification.md#session-qualification-what-the-tests-establish).

## Proof criteria

Prove the handoff on an ordinary edited job, with only the parent seeded and an empty child target. Independently observe one Cargo invocation, no compiler start for the unchanged selected library, actual consumption of the restored output, and fresh named verdicts matching clean Cargo. An edit to the library or an observed input outside its package must invalidate reuse. Verify cancellation, refusal and corrupt-output handling independently. Do not edit fingerprints to manufacture freshness.

First prove cold compilation in a stable input view while sibling producers write elsewhere. Preserve genuine direct, transitive, native and generated inputs, logical paths, diagnostics, metadata readiness and Cargo jobserver semantics. A hash of a live directory is not an immutable generation. If an input cannot be bound, report the first missing producer edge and keep the action local.

Keep diagnostic tracing separate from untraced, alternating wall-time measurements against the existing two-invocation reference. Include verification, materialization, tool execution and fresh tests. A correct but slower one-invocation run settles correctness only; do not migrate on that basis alone.

## Work that can run during proof

- **Proof owner:** implement and exercise the real producer-to-consumer boundary. Sole owner of the timing machine.
- **Acceptance owner:** build the public fixture and evidence checker. Missing evidence is unknown, never a pass.
- **Compatibility owner:** inventory existing entry points, error and exit contracts, strict-reader behavior, platform qualifications, tests and rollback boundaries.

## Post-proof implementation slices

Freeze interfaces based on the successful proof before parallel edits. Each slice has a separate worktree and one owner; integrate on one branch rather than shipping partial execution modes.

| Slice | Owns | Exit test |
| --- | --- | --- |
| Session and CLI | Request, lifecycle, policy propagation and both CLI front doors. Preserve Cargo selection and jobserver ownership. | `kiri build/test` and `cargo kiri build/test` reach the same engine with equivalent arguments and exit status. |
| Artifact state | Verified parent-state selection, immutable producer generations, consumer projections and cleanup. | Concurrent sibling writes, corrupt or missing files, cancellation and output collisions cannot substitute or partially publish an artifact. |
| Tool actions | Tool-neutral identity and lookup before launch; qualified local/remote execution, unsupported local work, authorized publication. | A compiler and a generator use the same contract; changed inputs miss; a verified hit starts neither tool nor worker. |
| Cargo adapter | Current Cargo invocation, readiness, diagnostics, output slots, and genuine downstream reads. | Real edited job skips the expensive compile in one Cargo invocation; changed inputs rebuild. No shadow Cargo scheduler. |
| Qualification and docs | Occurrence accounting, public examples, compatibility matrix and installation/rollback guide. | Fresh verdict and wall time are distinguished from lookup and execution. README describes only qualified behavior. |

## Compatibility gates

One integration owner coordinates dispatch in `src/main.rs` and `src/linux.rs`: only one component installs a product and only one reports the terminal verdict. Test both installed entry points for the same arguments, exit status, redirected output, cancellation and named test failures. Preserve native local operation on supported platforms.

A strict read-only client must not build, write or execute remotely on a final-result miss. A missing blob after a hit is an integrity failure, not permission to rebuild; preserve the previous export. Keep `--no-run` output readiness separate from a fresh verdict. Test installed binary selection A → B → A independently of ordinary source-edit recovery, including how incompatible cache entries miss safely.

## Integration and release

Retain the known-good binary and workload definition as rollback controls. Run the compatibility suite, changed-input controls and same-edit benchmark on the integrated release build. Ship the functional refactor together; enable it first for one assignment-bound opt-in job, prove rollback by restoring the previous binary selection, then widen deployment. No public private-workload receipts or credentials.
