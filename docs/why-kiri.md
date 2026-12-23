# Why Kiri?

A fresh CI runner needs to run a Rust test. Another runner already built the exact test executable. The cache still has the executable, but the libraries used to link it have been evicted.

**Should the test have to wait for those libraries to be rebuilt?**

If the executable is verified and all its runtime files are available, no. The linker needed those libraries. The test runner doesn't.

Kiri starts with that distinction. The goal is to let Rust projects use shared build infrastructure while keeping `Cargo.toml` and `Cargo.lock` as the source of truth, without maintaining a second build graph by hand.

## Where you ask the cache matters

Consider a test program linked from two libraries, `left` and `right`.

```text
                 app tests
                 /       \
              left       right
```

A compiler wrapper can ask whether a particular `rustc` command has run before. By then, Cargo has already decided to issue that command. Restoring a saved `target/` earlier can avoid issuing many commands, but it can also transfer files the test will never open.

Kiri asks whether it can supply `app tests` first. It computes a **recipe** from the inputs that determine the result. A hit lets it fetch the program and its runtime files, then run the test afresh. Computing the recipe can still require reading source files and walking the graph. The saving is that Kiri needn't query, fetch or rebuild every dependency to use the result.

On a miss, the distinction between Kiri's two modes matters:

| Situation | Workspace mode (default) | Unit mode (restricted experiment) |
| --- | --- | --- |
| Clean checkout, empty cache | Cargo builds the requested operation. The writer also pays to publish it. | Kiri first learns commands from Cargo. Calibration costs an extra compilation. |
| Same inputs, empty local target, final hit | Restore the requested outputs as a group. | The same final hit skips unit lookups altogether. |
| Edit `left` only | The group misses. Cargo handles the build again. | With a valid command layout, rebuild `left` and the test program. Fetch `right` if the linker needs it. |
| Edit a shared dependency of both libraries | The group misses again. | Both branches can miss. The closer the edit is to the base of the graph, the less work may be avoidable. |

On a developer machine with an intact `target/`, plain Cargo may already be faster. Kiri has to earn back the cost of hashing, lookup and materialization. A clean checkout is not the same benchmark as a local no-op.

## Where other tools fit

| Tool | What it provides | How Kiri differs |
| --- | --- | --- |
| [Cargo](https://doc.rust-lang.org/cargo/) | Dependency resolution, feature selection, build orchestration and local freshness checks. | Kiri looks for a reusable result even when the runner has no local build state. Cargo still supplies the build semantics. |
| [sccache](https://github.com/mozilla/sccache) and [cargo-reapi](https://github.com/TamedTornado/cargo-reapi/blob/3ef047ab33e66feaf7b3af885a40432ade2f9f60/README.md) | Reuse eligible compiler work through a wrapper. | Kiri can answer a final hit before Cargo issues compiler commands. |
| [Tuist Rust Cache](https://tuist.dev/en/docs/guides/features/cache/rust) | Restores eligible dependency artifacts and fingerprints before Cargo runs, then lets Cargo judge freshness. | Kiri tries the requested result before restoring dependency state. This matters when that state is large or missing. |
| [reclient](https://github.com/bazelbuild/reclient) | Remote caching and execution for commands supplied by a build system. | The caller chooses the action boundary. Wrapping a whole build enables an early lookup but makes invalidation coarse. Kiri's unit experiment aims to retain that early lookup **and** reuse smaller pieces after a miss. |
| [Siso](https://chromium.googlesource.com/build/+/refs/heads/main/siso/) | Uses knowledge of a Ninja graph to schedule work and manage artifacts. | Kiri takes inspiration from that approach but starts from Cargo requests rather than Ninja files. |
| [Bazel](https://bazel.build/) and [Buck2](https://buck2.build/) | Build systems with explicit action graphs and remote execution support. | Kiri targets teams that want to keep Cargo as their project interface. It does not offer equivalent general-purpose execution today. |
| [Buildbarn](https://github.com/buildbarn) and [NativeLink](https://github.com/TraceMachina/nativelink) | Infrastructure that serves the Remote Execution API (REAPI). | These are backends, not competing Cargo frontends. The [results](results.md) include storage trials with both. Speaking the protocol does not by itself establish interoperability with a particular deployment. |

## What you can verify today

**Demonstrated on a small fixture:** the [offline test](../tests/offline.rs) leaves only the final cache entry, a manifest and an executable. A fresh reader must perform one lookup and two object reads, invoke no compiler and run the test. A separate change to a dependency makes the assertion fail. Returning yesterday's passing program would fail that check.

**Implemented, with limits:** the public client supports local execution with a native REAPI storage client and a separate local proof backend. The experimental unit path is for native `test --lib` with pure Rust path libraries on a configured Linux ARM64 runner. A successful fixture does not establish general workspace support or a speed advantage.

**Still to prove:** safe fine-grained reuse across build scripts, procedural macros and native toolchains; repeatable cross-machine performance; and distributed execution. For example, a procedural macro can read a file outside its package. If that read isn't captured or prevented, a seemingly valid hit can return the wrong program. Avoiding a download is never worth accepting a stale result.

Read [how an invocation works](architecture.md), [how the planner selects work](planner.md), or [how to compare performance](performance.md). To reproduce the fixture, start with [Testing Kiri](qualification.md).
