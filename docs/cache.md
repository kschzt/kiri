# Cache protocol and trust

Kiri needs two kinds of storage. The **action cache (AC)** answers “which result was published for this recipe?” The **content-addressable store (CAS)** answers “give me the bytes with this digest and size.” An AC entry is a reference, not a guarantee that all its objects are still available.

## The ordinary compiler cache design

**Inputs.** Start with Cargo’s actual compiler command, including the toolchain, working directory, target, flags and dependency artifacts. Ask rustc for dep-info using the current invocation. Hash the bytes at each reported path and bind the reported environment values, distinguishing unset from empty. An unchanged depfile can name an `include_str!` input whose contents have changed. An old depfile also won't name a competing module file that did not exist last time. Dep-info corroborates reads; it does not prove that arbitrary build scripts, proc macros, or compiler and linker searches had no other inputs. Reuse a unit only when those inputs and the compiler’s view of them are accounted for; otherwise let Cargo run it locally.

**Storage and installation.** The same trust model applies to a local disk store and a shared REAPI service such as NativeLink. A local directory's write permissions, or the shared store's writer credentials and access policy, determine who can publish. Restrict both the action index and its referenced objects. For the expected action, verify the result manifest, output names and modes, and each object's digest and size before exposing the files to Cargo. A digest mismatch or missing referenced object is an integrity error, not an ordinary cache miss. Never install a partial result. Run requested tests even when the executable hits.

**Publication.** A unit result records one compiler invocation, not the verdict of the enclosing Cargo command. An authorized writer may publish the unit immediately after rustc exits successfully and every declared output is present and verified. A failed rustc invocation or a missing output publishes no result for that unit. Whole-step publication requires the entire requested step to succeed. A later test failure prevents that whole-step result but does not retract units already published; requested tests always run fresh.

**Deployment.** Ordinary local rustc is the fallback on a miss or unsupported action. No sandbox or remote execution pool is required by this design. If your builders execute untrusted code, separate that code from the credentials and store namespace trusted by readers. Without that separation, anyone able to write as the builder is effectively a trusted writer.

The [experimental quickstart](../README.md#try-a-restore-on-linux-experimental) restores a library from a private disk store. The [combined worker](runner-rollout.md#combined-worker) works with a shared store.

## A remote lookup

1. Encode the recipe hash and size in a versioned `kiri-index-v1` command. The resulting action digest is the key for `GetActionResult` in the configured instance.
2. Resolve the returned document reference in CAS. Validate the document against the requested recipe, execution identity, inventory and allowed output paths.
3. Retrieve the selected output blobs, checking sizes and hashes before use. Materialize them in a fresh tree. Export only to a new destination or run the test harnesses there.

If the CLI reports `storage client deadline exceeded`, Kiri stopped waiting for a storage operation. This is not a cache miss. During a restore, Kiri stops before exporting outputs or launching tests. A gRPC deadline status instead appears as `storage DeadlineExceeded`.

The index command is a convention between Kiri clients. **It is not a command to send to a worker.** Another REAPI client using the same store won't automatically get a cache hit for an equivalent Cargo command.

## Publication order

A writer identifies missing objects with `FindMissingBlobs`. The transport supports batch operations for small objects and ByteStream for large transfers. Publish the payloads and result document before making the result discoverable with `UpdateActionResult`. A failed upload must not be presented as a successful publication.

There is no atomic transaction spanning the AC and CAS. Objects may be evicted after publication. A missing referenced object is different from an ordinary AC miss; corrupt bytes are different again.

## Who can publish code?

A hash verifies the bytes match a reference. It **does not authenticate the author of that reference**. A malicious writer could publish a malicious executable and its correct hash together.

- Give publication rights only to trusted producers. Enforce read-only access on the server as well as in the client. Keep untrusted projects in separate authorization domains.
- Keep client credentials outside the build and test sandbox. The client can contact storage; the compiler and test programs do not need that route.
- Treat a cache reader as a consumer of executable code. Isolate restored tests just as you would freshly compiled ones.
