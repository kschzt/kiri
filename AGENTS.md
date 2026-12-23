# Working on Kiri

Optimize for the time from a developer's edit to the **same correct, fresh verdict as Cargo**. A higher cache-hit rate or more remote compiler starts is not a win if the build finishes later.

## Choose the work

Start with the user's Cargo command and the edit that exposed the problem. Read the [roadmap](ROADMAP.md) to distinguish supported workflows from experiments, and the [results](docs/results.md) to see what has actually been measured. Prefer fixing a real miss, wrong result, or slow path over adding a configuration knob.

Cargo decides what needs building. Kiri should reuse a verified result, run an eligible action remotely, or leave the action local. Make that decision per action: one build script that needs the local machine shouldn't prevent an unrelated library from using a worker. If Kiri can't establish the inputs or execution environment, don't guess. Explain the local decision rather than asking users to reshape their dependency graph.

## Prove the change

1. Reproduce the issue and state the expected Cargo result. Use [CONTRIBUTING.md](CONTRIBUTING.md) to find the code that owns the decision, its tests, and the relevant check commands.
2. Exercise the boundary you changed. For reuse, test both a valid hit and an edit that **must miss**; a deliberately failing test should still fail by name. For remote compilation, distinguish a worker execution from a cache hit or local fallback. Building a test binary is not running its tests.
3. Rerun the original workload. For a speed claim, record the revision, toolchain, command, what persisted, wall time to the same verdict, and work done locally and remotely. Compare developer edits with warm Cargo, not just an empty target. Include lookup, verification and transfer time. Update the relevant [results section](docs/results.md), including slower or refused cases.

## Land the work

Use a focused PR and the repository's required checks. Keep benchmark fixtures and reports reproducible without private source, paths, credentials, or raw environment dumps. Bring changes to compatibility promises, shared-cache trust, or release policy to maintainers for an explicit decision. This guide grants no release or infrastructure permissions.
