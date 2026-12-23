# Kiri engineering principles

These principles guide design and review. They describe the standard we're aiming for. The [architecture](architecture.md) separates the intended design from what works today, and the [benchmarks](results.md) show what we've verified.

## Correctness comes first

A cache miss costs time. A false hit can ship the wrong program. If Kiri can't account for an input, decline reuse and explain why. For example, a build script may change behavior when a previously absent file appears. Hashing only the files it read last time won't catch that change.

For every new reuse path, show a hit and a change that must invalidate it. Compare against uncached Cargo. For tests, include a change that turns a pass into a failure. Cache the executable and run it again; never reuse yesterday's verdict. Publish at the scope that succeeded: a verified, complete rustc result can be shared even if a later test fails. A whole-step result cannot.

Use rustc’s view of the current invocation, not the package’s union of features or the previous build’s file list. Recheck what was read and what could change resolution. If a new `mod.rs` would make a module ambiguous, the old output must not turn a compiler error into a hit. Unqualified units run under ordinary local Cargo semantics; don't weaken the key to make them cacheable.

## Keep Cargo familiar

A project shouldn't need a second set of build definitions to get faster builds. Respect Cargo's dependency resolution, features and profiles. If Kiri can't preserve the meaning of an option, reject it clearly rather than silently dropping it.

## Avoid work before placing it

Siso is the inspiration: it brings remote execution to Ninja builds without making remote execution the goal. Kiri applies that idea to Cargo. Start with the output the developer asked for. If a verified test executable is already available, run it; don't dispatch its compiler or fetch its intermediate libraries just because workers are idle. If Cargo can reuse an intact local target, don't download a replacement merely to record a cache hit.

For the work that remains, exploit parallelism where it shortens the build. Judge placement by time to usable outputs or a fresh test verdict, not by remote action count or occupied slots.

## Explain the result first

A developer running tests wants to know whether they passed. If Kiri reused the executable but the test failed, show the failing test and its diagnostic first. A cache hit is not the headline. Never hide a failure, a refusal, or an action the developer needs to take behind verbose output.

When someone asks why the second build was slow, explain what ran and why in Cargo terms. If Kiri knows a dependency changed, name it; if it doesn't know why Cargo rebuilt a crate, say so. Make timings, cache keys, and worker traces available for a deeper investigation without requiring them to understand the first answer. Use the same order in guides: outcome, explanation, evidence.

## Make local use worthwhile

A developer working alone should benefit without an account, a server or a subscription. Keep the local path useful in its own right. Compare it with Cargo using a retained `target/`, not just with a cold build. Today the [offline proof](qualification.md) still requires a configured runner and SDK.

The ordinary compiler cache is designed for builds you trust on the machine where you already run Cargo. Isolation is an optional deployment choice, not a prerequisite for a local disk cache. A sandbox is useful for untrusted builds; it is not a substitute for tracking inputs or controlling who can publish results.

## Keep the backend replaceable

Use standard REAPI services for shared storage. Keep provider-specific behavior out of the planner and make remote execution optional. Document which backends have actually been tested. A client that speaks the protocol hasn't necessarily proved interoperability.

Treat permission to publish executable artifacts as a trust decision. A matching digest verifies bytes, not who produced them. Use store permissions to separate readers from trusted writers. Keep shared-store write credentials away from code you would not trust to publish. See [cache and trust](cache.md).

## Measure the work the user cares about

Time the command through usable outputs or a fresh test verdict. Include preparation, publication, transfer and materialization costs where they apply. If the goal is to avoid intermediate downloads, count the reads or remove the intermediates and repeat the trial.

Publish the [method](performance.md), workload, baseline, sample count and limitations alongside the numbers. Record regressions and losing comparisons as well as wins. Keep failed trials visible when a later fix succeeds.

## Make the design easy to challenge

A contributor should be able to follow a cache decision from a small example to the code and its tests. When a change introduces a new assumption, document why it is safe, how to reproduce the behavior, and when Kiri refuses reuse. Keep those notes close to the [planner](planner.md) or [cache protocol](cache.md) they describe.

## Choose permissive licensing

Kiri uses the [MIT License](../LICENSE).
