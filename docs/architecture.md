# How Kiri builds a result

Suppose you ask for `cargo kiri test --workspace --tests` on a clean runner. You need the test programs and their runtime files. You don't need a copy of every library that went into the linker, and yesterday's passing verdict doesn't answer today's question.

Kiri separates **producing the programs** from **running them**. It can reuse the first step. It always runs the requested tests afresh on a successful restore.

The [SDK](sdk.md) supplies the compiler, linker and system libraries. Its identity matters even when the source and `Cargo.lock` are unchanged.

## Who owns the build session?

In the intended design, `kiri test` is the process the caller starts and waits for. Kiri launches the workspace-selected Cargo **once**, with its compiler wrapper already configured. This is the actual build, not a preliminary planning command.

```text
Caller
  └─ kiri test …                 Owns the session and waits for the verdict
       └─ stock cargo test …     Resolves packages and schedules the build
            │
            ├─ Cargo finds A fresh → no compiler request for A
            │
            ├─ Cargo requests a compile → wrapper asks the parent Kiri session
            │                              ├─ Verified hit: supply outputs
            │                              ├─ Eligible miss: execute and verify
            │                              └─ Unsupported: run locally if allowed
            │
            ├─ Cargo schedules B, which needs A
            │    └─ For a session-supplied A, deliver that exact artifact:
            │       a stable file for a local tool, a CAS digest for a worker
            │
            └─ Cargo runs the selected tests with this invocation’s inputs
                 └─ Kiri returns the verdict to the caller
```

The wrapper does not start another Cargo build. Requests from different compilers reach the same session, so a consumer need not rediscover its producer’s output in a changing target directory. `RUSTC_WRAPPER` covers compiler requests; linkers and generators are separate actions only when Kiri can capture them independently. See the [refactor plan](session-refactor.md) for qualification gates.

## Intended architecture: avoid the action first

Like Siso with Ninja, Kiri starts with the requested output. Cargo still decides which units are fresh. On a fresh runner after an edit, the parent build is a place to look for reusable products, not proof that they are valid.

```text
kiri test …  (or cargo kiri test …)
  │
  ▼
Parent Kiri session: load policy; ask what outputs the caller needs.
  │
  ├─ Verified final result? Supply the program and runtime files;
  │  run the selected tests fresh. No compiler or worker needed.
  ├─ Final miss under strict reader policy? Stop. No build or write.
  │
  └─ Build permitted: consult parent manifests. No bulk restore required.
       │  Install verified Cargo state early where it can avoid work.
       ▼
     Start workspace-selected Cargo ONCE, with Kiri’s wrapper configured.
       │
       ├─ Cargo says Fresh → no compiler request, no per-action lookup.
       │
       └─ Cargo requests a compile → wrapper contacts the same session.
            │
            ├─ Cannot establish the action’s inputs or execution environment?
            │    Delegate locally if allowed; otherwise refuse. An ordinary
            │    local exec does not give Kiri a verified result to publish.
            │
            └─ Qualified action → look up its digest BEFORE launching the tool.
                 │
                 ├─ Hit → fetch and verify declared outputs and diagnostics.
                 │        Missing or corrupt payload? Stop; do not rebuild.
                 │
                 └─ Miss → if permitted, run on a worker or supervise a local
                           compile. Observe successful completion and verify
                           outputs; publish only with writer authority.
                               │
            Verified hit or successful execution
                 │
                 ├─ Local consumer: supply the exact artifact at its expected
                 │  path and keep it stable until the consumer has used it.
                 └─ Remote consumer: pass the CAS digest as an input; no need
                    to download an intermediate just to upload it again.

     Cargo continues scheduling dependents in the same build. For a test
     request, run the selected harnesses with this invocation’s runtime inputs.
     Kiri returns the fresh verdict (or reports a refusal without a verdict).
```

There are two distinct ways to avoid execution: Cargo can recognize a verified product as fresh and never request a tool, or the tool can be requested and satisfied by an Action Cache hit. Neither is a worker execution. Only materialize bytes where the consumer needs them. For tests, measure through the fresh verdict, not just delivery of the executable.

This diagram describes the design. On an unmanaged Unix checkout, the installed `kiri build`, `check` and `test` commands run your Cargo and leave every compiler request to it; they restore and publish nothing. A cache connection does not authorize writer or worker execution. A strict read-only client stops on a final-result miss. See [measured results](results.md) and [remote execution support](remote-execution.md) for what has been demonstrated.

## Follow one invocation

1. **Select the inputs.** [The CLI](../src/main.rs) reads the [runner policy](../src/policy.rs) and [parses the Cargo request](../src/cargo.rs). The configured snapshot supplies the source, not the directory from which you launched Kiri. This is an experimental Linux ARM64 runner setup, not an installer for a developer laptop.
2. **Ask for the final result.** Kiri derives a recipe for the requested operation and queries the action cache. Preparing that key still costs work: the source and build environment have to be identified.
3. **On a hit**, fetch and validate the result document, then fetch the outputs it describes. A final hit skips both Cargo compilation and the unit planner. No retained `target/` is required.
4. **On a miss**, a writer builds locally, records the output inventory and publishes the objects before the cache entry. A strict reader stops instead. A reader silently rebuilding would make a cache trial meaningless.
5. **Consume the result.** A build can export outputs to a new absolute destination. A test invocation launches the harnesses in isolation. A successful publication followed by a failing test is a valid outcome: Kiri cached a program, not a verdict.

## Hand off test executables without running them

`cargo kiri test --workspace --no-run --kiri-out /absolute/new-directory` asks Cargo to compile, not list or run, the selected test programs. The build-only request has its own cache key. Both a writer and a reader install the same inventory at `inventory.json`; `passed: null` in the invocation metrics means there is no test verdict. An unsuccessful Cargo build does not publish an action or install an export.

Read `meta.test_programs` in the inventory. Each row has Cargo's `package_id`, target `kind` and `name`, and `test` (Cargo's `profile.test`, not a test result). A `false` row is a supporting executable, not a harness to run. Join the export root with the row's relative `path`; `manifest.outputs[path]` gives its SHA-256 and size. Kiri checks the installed regular files and their exact `0755` modes in private staging before atomically exposing the directory.

This exports **workspace executables reported by Cargo**, not a relocatable Cargo target tree. It requires at least one test executable. It does not supply dynamic libraries, build-script output directories, launch environments, working directories, test case lists or doctests. A consumer needing those must arrange and verify them independently or use ordinary Cargo. Build scripts and procedural macros still run as needed during compilation. Harness arguments, user-selected message formats, control, unit and retained-output modes are not accepted for this handoff.

## What decides which commands to run?

| Mode | On a final miss | Useful when |
| --- | --- | --- |
| Workspace (default) | Invoke Cargo for the requested operation in a clean sandbox. | Cargo needs to handle features, build scripts, procedural macros or linking. One changed input can invalidate the whole operation. |
| Unit (`--kiri-units`) | Capture or reuse a restricted Cargo command blueprint, then resolve missing units. | Studying incremental reuse in a supported pure Rust path-library fixture. Initial calibration costs extra compilation. |
| Control (`--kiri-control`) | A writer invokes uncached Cargo instead of using the result cache. | Checking behavior against Cargo in the same environment. This is not a bare-Cargo timing baseline. |

Workspace mode is not a general per-crate cache. In particular, seeing hundreds of Cargo units in an inventory does not mean Kiri independently scheduled those units.

## Where Kiri fits

A compiler wrapper normally sees a command after the build system decides to issue it. A general execution client such as [reclient](https://github.com/bazelbuild/reclient) can also receive a whole build as a single action. That moves the cache lookup earlier but makes the action coarse. Kiri asks for the final result first and, in unit mode, can ask the same question about individual dependencies after a miss.

The inspiration from [Siso](https://chromium.googlesource.com/build/+/refs/heads/main/siso/) is to use knowledge of the build graph to avoid work. Kiri does not require Ninja files, Bazel rules or a reproxy daemon. Cargo remains the source of the compiler commands; Kiri does not implement a replacement package resolver.

Continue with [the planner](planner.md), [cache protocol and trust](cache.md), [measuring performance](performance.md), or [the remote execution design](remote-execution.md). For commands and setup, use [Testing Kiri](qualification.md).
