# Single-rustc remote execution trial

This standalone driver resolves fixed rustc actions (single or graph), not a Cargo build. Normal `cargo kiri` remains storage-only; there is no runtime switch, lookup miss or error that redirects its requests to a worker. `kiri-rustc-re` requires the `remote-execution` Cargo feature, separate operator policy and an explicit trial argument. An `offline-proof` build cannot run it live. No new crates or lock regeneration.

## Gates before a live trial

1. On a credential-free Linux ARM64 runner with Rust 1.94.0 and verified offline dependencies, run from the source root:

   ```sh
   cargo test --locked --offline --all-targets
   cargo test --locked --offline --features remote-execution --all-targets
   cargo build --locked --offline --release --features remote-execution --bin kiri-rustc-re
   sha256sum target/release/kiri-rustc-re Cargo.lock
   ```

   The feature tests use synthetic stream events, including disconnects and errors; these are not worker evidence. Install only the reviewed binary at a canonical operator-owned path on the dedicated unprivileged Linux ARM64 client. No build or checkout credentials on the client.

2. Require an **already authorized**, physically or logically isolated execution service with its **own TLS authority/endpoint**, instance and client identity. Do not point at or change permissions on any cache endpoint. Minimum client RPCs on the execution instance: read-only `GetActionResult` for warm modes, `FindMissingBlobs`, `BatchUpdateBlobs`, `BatchReadBlobs`, `Execute`, `WaitExecution`. No direct `UpdateActionResult`, admin, worker registration, cross-instance or general AC permission. Warm qualification requires service/worker AC publication in that instance; the client never writes action results. Do not assume the scheduler looks up AC during Execute. The old cache principals must still be denied Execute and access to this instance. Verify ACL evidence at the server; path suffixes and local role labels are not authorization. Keep mTLS identity, checkout, host mounts and network **out of the action sandbox**.

3. The endpoint must support SHA-256 REAPI v2.2 `Action.platform`, `Command.output_paths` and a sufficient batch size. For the existing OCI worker class described here, it must enforce `container-image` **exactly**. For a separately provisioned SDK route see [verified-SDK workers](#optional-verified-sdk-worker-class). Approve an immutable, single-platform ARM64 OCI manifest digest (not a tag or mutable worker label). Verify independently that the admitted image has `/opt/rust/bin/rustc` 1.94.0 and the `/opt/rust` sysroot with `core` for `aarch64-unknown-linux-gnu`. Record the manifest digest, compiler `-vV`, and the worker's enforced image, environment and sandbox policy outside Kiri. No alternate worker image on failure. The action does not need a shell, Cargo, dependency downloads, linker or network. The worker must provide a fresh writable execution root/temp, only immutable image files and declared inputs, no inherited client environment, no clock/path-dependent build configuration or ambient credentials. A platform property is a request, **not** remote attestation.

4. Establish the expected output **before contacting the endpoint**. In the independently verified same image/platform, mount the pinned package read-only at `$SRC`, with no network or credentials. From a new empty private writable directory copy the fixture, run the exact argv below, and retain the output and hash as control evidence:

   ```sh
   umask 077
   cp -R "$SRC/src/execution/fixture/src" ./src
   env -i /opt/rust/bin/rustc --sysroot=/opt/rust --edition=2021 --crate-name=kiri_fixture \
     --crate-type=lib --target=aarch64-unknown-linux-gnu -Cpanic=abort -Cdebuginfo=0 \
     -Copt-level=1 -Cmetadata=kiri_fixture_v1 --emit=obj src/lib.rs -o fixture.o
   sha256sum fixture.o
   wc -c <fixture.o
   ```

   Supply that SHA-256 and exact length, never a digest learned from an Execute reply. The service will get only the embedded two public-safe Rust files, their two Directory messages, compiler Command and Action. No local workspace walk. A change to the worker image or Merkle root changes the action digest; the trial/disposition does not.

5. Operator-controlled `/etc/kiri-rustc-re/{policy.json,ca.pem,client.pem,client.key}` on the client only. Canonical root-owned regular files and ancestors, no group/world writes, key readable only by root and the dedicated role group. Do **not** reuse cache certs. Example policy template (substitute approved values; size is illustrative):

   ```json
   {
     "endpoint": "https://exec.example:443",
     "domain": "exec.example",
     "instance": "trial/rustc-exec",
     "worker_image": "docker://registry.example/rustc@sha256:<64 lowercase hex>",
     "expected_object": { "hash": "<64 lowercase hex>", "size": 1234 }
   }
   ```

   Policy/credentials/endpoint cannot be supplied via the CLI, environment or checkout. Use a disposable dedicated instance or exclusive trial window, no unrelated work on this action. Do not delete cache entries or inject faults on a live service.

### Optional verified-SDK worker class

The existing OCI policy, `container-image` Action property, and `/rustc-exec` namespace remain unchanged. As an alternative, the operator may select a pre-qualified immutable SDK worker **only if the backend already has an exact-match routing contract**. This option does not register workers, grant access, check out an SDK, or enable an endpoint. Without independent provisioning evidence, do not use it.

* In `policy.json` omit `worker_image`, set `worker_sdk_sha256` to the independently measured lowercase SHA-256 of the immutable SDK artifact, and select a separate instance ending in `/rustc-sdk-exec`. Specify exactly one worker identity. Do not copy OCI control pins: generate controls with the matching verified SDK, runtime and sandbox. The same rustc path, sysroot, target, isolation and output verification requirements apply. The namespace must enforce distinct AC/CAS/worker routing and least-privilege ACLs, not merely have a different name.
* Separately root-install `/etc/kiri-rustc-re/sdk-route.json` from the backend operator's verified worker admission and route record, **not** from client policy or a worker's self-reported label. For example (substitute actual approved values):

  ```json
  {
    "endpoint": "https://exec.example:443", "domain": "exec.example",
    "instance": "trial/rustc-sdk-exec", "verified_sdk_sha256": "<64 lowercase hex>",
    "properties": [{"name":"kiri-sdk-sha256", "value":"<same 64 lowercase hex>"}]
  }
  ```

* Only use this record after independently verifying the read-only SDK bytes and the complete execution environment on **every** eligible ARM64 worker, fixing host/runtime inputs not inside the SDK, and establishing that the scheduler rejects absent, unknown or mismatched properties instead of using a default pool. Revalidate or withdraw the record on changes. Ordinary REAPI capabilities do not attest a worker mount or advertise enforcement of this custom property. The file is the operator's trusted prerequisite, not fresh remote attestation.
* Before any connection (including warm AC reads), the driver compares endpoint, TLS domain, instance, verified measurement and complete property list. Missing evidence, a malformed pin, cross-class instance, extra property or mismatch is a hard failure. Every fixed and graph Action embeds the selected property in REAPI `Action.platform`; both AC and Execute use **that exact digest**. No retry with a different property, identity or namespace. Receipts include `instance` and `action_platform`; use backend evidence to confirm the worker measurement and route. An AC hit is not worker evidence.

The existing locked offline test commands above cover policy rejection, property/key separation, and fixed/graph Action encoding. They do not prove a backend implements SDK routing. The qualification commands below require separate, independently approved runner capacity and values for the selected worker class.

## Prove execution, then distinguish a hit

Only on the authorized client, using a fresh private evidence directory `$E` and installed `$BIN`; retain stdout receipt and exit status separately. Stop on any nonzero exit; do not retry an ambiguous submission as part of the same proof.

```sh
set -eu
umask 077
env -i "$BIN" execute >"$E/execute.json"
env -i "$BIN" expect-cache-hit >"$E/hit.json"
jq -es 'length == 2 and
  (.[0].outcome == "reported-execution" and .[0].execute_calls == 1 and
   .[0].resolution.client_ac == "bypassed" and .[0].resolution.server_cached_result == false) and
  (.[1].outcome == "client-ac-hit" and .[1].execute_calls == 0 and .[1].cas.lookup_attempts == 1 and
   .[1].resolution.server_cached_result == null and .[1].resolution.operation_name_sha256 == null) and
  (.[0].action == .[1].action and .[0].verified_output == .[1].verified_output) and
  all(.[]; .output_path == "fixture.o" and .cas.ac_updates == 0)' "$E/execute.json" "$E/hit.json"
```

`execute` bypasses client AC and forces Execute. `warm` and `expect-cache-hit` first send authenticated GetActionResult keyed by the **actual Action digest**, not the storage recipe index. Validate successful compiler status, the exact single non-executable output file (no extras, directories or links), and its independent control digest/size. FindMissingBlobs must confirm CAS residency; for the fixed fixture the hit is also downloaded and hashed before returning. A verified hit needs no upload or Execute. A gRPC NOT_FOUND from Get permits one ordinary Execute; a valid AC result referencing a confirmed missing output permits one **forced** Execute. A mismatched digest/path, corrupt bytes, denied access, malformed response or timeout is not a miss. If the permitted submission itself returns an unusable result, fail rather than resubmit the fixed action. No local compile, AC write or activation.

`resolution.client_ac` is `bypassed`, `hit`, `miss`, or `evicted`. `resolution.server_cached_result` is **null when no Execute was sent**, otherwise the actual ExecuteResponse flag. A true flag is a `server-cache-hit`, not a client AC hit. A false flag is `reported-execution`, not proof of a physical compile. `warm` accepts any verified disposition. `expect-cache-hit` rejects a noncached execution even if output bytes match; it can submit work on a true miss/eviction. The recipe above requires specifically a client AC hit. Verify server logs: exact Get key on the second invocation, no Execute and no worker start; on the first, match the operation name hash, action digest, pinned worker start/finish and compiler exit. `physical_worker_starts` stays null in receipts: client RPCs cannot establish worker activity or rule out coalescing. Keep evidence private.

## Limits and failure semantics

* Only the embedded `no_std` library compiled to one native object (max 512 KiB). No replay of arbitrary rustc commands, full Cargo graph, proc macros, linker, executable testing, capability negotiation or general worker scheduling. A restricted service that ignores `Action.platform` does not qualify. Only the exact approved output is accepted, even if a different output might be semantically equivalent.
* Upload/download/connect phases each have a 30 s outer limit. Action time limit 30 s; execution session 120 s total including queueing, with 20 s stream idle/open limit. Loss of a known stream on EOF, `UNAVAILABLE` or `DEADLINE_EXCEEDED` may reconnect via `WaitExecution` **for the same operation** up to three times. No operation name, NotFound, denial, wrong operation, wrong result or expired budget: fail, no second Execute, local compile, cache recipe lookup or fallback. The server may continue or complete work after disconnect, client death or deadline; no cancel/admin permission requested. Investigate with operator evidence, not blind resubmission.
* Authorization, scheduling, worker isolation and real execution/cache behavior require server-side proof. This recipe and unit tests are not a benchmark, live interoperability result or qualification of other builds.

## Multi-crate graph qualification (separate opt-in)

Use only authorized spare runner capacity. Apply all the build, trust, single-platform image, endpoint and ACL gates above; do not modify an existing cache endpoint. Keep the approved single-action policy values and pin. The graph additionally requires an operator-owned `graph` control map. No additional service method beyond the single warm fixture, new dependency, credential, or change to normal Cargo unit execution. Run the same two `cargo test` commands and the release build from [step 1](#gates-before-a-live-trial) before any live qualification.

The fixture is six crates: `leaf → middle → left → answer`, and `shared → left` plus `shared → right → answer`. One producer per node; at most two actions in flight, ordered by longest downstream chain among ready nodes. This is a fixed fixture and an equal-cost critical-path heuristic, not general Cargo graph extraction or a performance claim. The worker receives direct `--extern`s and the full transitive `deps/` rlib directory via Merkle file nodes referencing prior action **results**. The client stages only sources, Directory, Command and Action bytes. It refuses inline artifact contents and will not fetch an rlib even to repair it.

**Independent controls first.** Inside the pinned, networkless worker SDK, as a non-root user, start in a fresh empty private execution root with the same stable sandbox path as the service. Put `$E` at a new absolute path outside that root and mount the reviewed package at `$SRC`. The script needs `/bin/sh`, coreutils, `jq` and the real Rust SDK. It drives rustc sequentially with explicit on-disk rlibs, without Kiri or service access. Repeat in another clean sandbox and compare `graph.json`; do not accept unstable rlibs, mismatched paths or a substituted toolchain.

```sh
G="$SRC/src/execution/graph"
env -i PATH=/usr/bin:/bin /bin/sh "$G/control.sh" "$G/fixture" "$E"
```

On an authorized credential-free native ARM64 control runner with a C linker, validate the **independently built** objects before accepting their pins. Never run a service-supplied object on the client.

```sh
printf '%s\n' 'extern unsigned kiri_graph_value(void);' \
  'int main(void) { return kiri_graph_value() != EXPECTED; }' >"$E/check.c"
cc -DEXPECTED=42 "$E/check.c" "$E/base/answer.o" -o "$E/check-base" && "$E/check-base"
cc -DEXPECTED=112 "$E/check.c" "$E/leaf/answer.o" -o "$E/check-leaf" && "$E/check-leaf"
```

Retain the control evidence. Set `policy.json`'s optional `graph` field to the **contents** of `$E/graph.json`, never pins from service results. It contains `{base:{leaf,middle,shared,left,right,answer},leaf:{...}}` where each value is a SHA-256/size pair. Both controls must match for shared/right and differ for all four leaf-dependent outputs. Each returned action output must match its respective control pin before a downstream action can use it. Only the final object's bytes are client-verified, by reading and hashing from CAS.

**Cold base, then fresh changed leaf.** Use a new dedicated execution instance with no pre-existing graph entries. In one exclusive window on the authorized client, start a new process and new scratch for each command; keep only the service CAS/AC and operator pins between runs. `$R` is a new private evidence directory. `graph-base` bypasses both client and server lookup for every node. `graph-warm` reuses the base input bytes and action digests, explicitly looking up each node before staging; it accepts and reports a verified miss/repair as well as a hit. `graph-leaf` changes only the embedded leaf, enables cache lookup on every node, and requires two hits and four actual misses. A previously populated changed-leaf graph is not a valid fresh trial. Neither mode silently accepts an unexpected disposition.

```sh
set -eu
umask 077
env -i "$BIN" graph-base >"$R/base.json"
env -i "$BIN" graph-warm >"$R/warm.json"
env -i "$BIN" graph-leaf >"$R/leaf.json"
jq -es '(.[0].schedule.jobs | INDEX(.unit)) as $base | .[0].verified_output == .[1].verified_output and
  (.[1] | .execute_calls == 0 and .client_ac_hits == 6 and .cas.lookup_attempts == 6 and
  .server_cache_hits == 0 and .reported_executions == 0 and .cas.read_attempts == 1 and
  .intermediate_download_bytes == 0 and all(.schedule.jobs[]; .action == $base[.unit].action and
    .resolution.client_ac == "hit" and .resolution.operation_name_sha256 == null))' "$R/base.json" "$R/warm.json"
jq -es '
  def units: .schedule.jobs | INDEX(.unit);
  (.[0]|units) as $b | (.[1]|units) as $l |
  length == 2 and .[0].variant == "base" and .[1].variant == "leaf" and
  .[0].execute_calls == 6 and .[0].cas.lookup_attempts == 0 and .[0].reported_executions == 6 and
  .[1].execute_calls == 4 and .[1].cas.lookup_attempts == 6 and .[1].client_ac_hits == 2 and .[1].reported_executions == 4 and
  all(.[]; .outcome == "graph-verified" and .server_cache_hits == 0 and
      (.schedule.jobs|length) == 6 and (.schedule.repairs|length) == 0 and
      .schedule.peak_in_flight == 2 and .intermediate_read_attempts == 0 and
      .intermediate_download_bytes == 0 and .cas.read_attempts == 1 and
      .cas.cas_download_bytes == .verified_output.size and .cas.ac_updates == 0) and
  ($b|length) == 6 and ($l|length) == 6 and
  all($b[]; .resolution.client_ac == "bypassed" and .resolution.skip_cache_lookup and .resolution.server_cached_result == false) and
  all("shared","right"; $l[.].resolution.client_ac == "hit" and $l[.].resolution.server_cached_result == null and $b[.].action == $l[.].action and $b[.].output == $l[.].output) and
  all("leaf","middle","left","answer"; $l[.].resolution.client_ac == "miss" and $l[.].resolution.server_cached_result == false and $b[.].action != $l[.].action and $b[.].output != $l[.].output) and
  .[0].verified_output != .[1].verified_output' "$R/base.json" "$R/leaf.json"
```

Require server evidence matching each operation name hash, action digest and time window: six worker starts on base (one shared); six AC reads and **zero** submissions/worker starts on warm; four changed-leaf starts and **no** shared/right submission/start on the changed-leaf run. Inspect start/end times for actual independent branch overlap; client frontier depth does not prove worker concurrency. Match the client identity's sole BatchRead to `answer.o` in each run, no ByteStream read, no intermediate download and no AC update. Worker-side operand reads are expected. Compare final SHA-256 **and size** to the independent controls. Client counters measure logical verified payloads, not network bytes or server behavior.

**Eviction, not fallback.** The client probes CAS for known prerequisite outputs before a consumer and for `answer.o` before retrieval. A submission rejected with structured REAPI `FAILED_PRECONDITION` can trigger repair only for `MISSING blobs/<hash>/<size>` entries in that action's own closure, all reconfirmed by `FindMissingBlobs`. A final per-item NotFound also requires confirmation. Local closure blobs are restaged; missing producer blobs cause forced producer execution and the original control digest is still required. Admission pauses, in-flight results are drained, and reports are combined before repair. A stale AC payload found during initial lookup is recorded as `client_ac=evicted` and permits only one forced submission in that resolution; this is separate from scheduler repair rounds. Maximum two scheduler repair rounds per graph, ten-minute overall budget, original per-RPC/action limits. Generic preconditions, loss of a known operation, integrity, authorization, transport ambiguity or repeat eviction beyond budget fail closed. An aborted graph may leave already submitted work running. A clean qualification receipt must have **no repairs**; qualify eviction separately with the credential-free synthetic regression tests, not by deleting live objects or changing endpoint permissions.
