# Testing Kiri

You can build Kiri and run its regular tests with Cargo. You don't need a cloud account, a cache server or access to private infrastructure.

## Session qualification: what the tests establish

- **Installed commands (macOS, stock Cargo 1.94):** `kiri test` and `cargo kiri test` preserved filters, fresh named verdicts and failure exit 101. Cancellation stopped the harness and its sleeping child. Switching complete installations A → B → A kept the helper paired with its client and ran a fresh check each time. This tests local binary rollback, not deployment authorization.
- **Verified outputs (Linux):** staging a verified file is not enough to tell Cargo it is ready. The target-view fixture checks that the consumer reads the verified bytes at the original path while siblings can write unrelated outputs. Helper loss or explicit revocation invalidates the view. Shutdown must keep it mounted until live consumers in Cargo’s process group have stopped; this is not containment for processes that deliberately detach.
- **Limits:** a development harness that supplies a trusted issuer does not qualify an ordinary installed CLI for a shared runner. Check that the installed entry point selects the authorized helper, restores from a parent-only store, rebuilds changed inputs, and handles cancellation through the fresh verdict before enabling it for a job.

See the [session fixture](../tests/fixtures/session/README.md) for reproduction and the [architecture diagram](architecture.md#intended-architecture-avoid-the-action-first) for where each check applies.

## Windows local-mode qualification

The Windows probe targets a standard (non-elevated) user, native x64 MSVC Rust tools, a machine-installed Visual C++ toolchain and Windows SDK, and a private local NTFS cache. It does not cover developer-shell-only toolchains, caller-supplied linker search directories, or cross compilation. Kiri clears the child environment and supplies machine folder locations for Visual Studio discovery, not the caller's full `PATH` or `LIB`.

The [acceptance script](../scripts/check-native-windows.ps1) first links and runs a test with plain Cargo under the standard account. This is a control, not a Kiri pass: qualification requires the subsequent Kiri cold, retained, edit, and refusal checks to complete.

## Packaged workspace edits on Apple Silicon and Windows x64 MSVC

Both native jobs run the same [two-member workspace probe](../scripts/native-member-edit.rs) with the [pinned toolchain](../rust-toolchain.toml). Valid builds keep the same private `--cargo-owned` target. Editing a dependency’s compile-time input recompiles both crates and makes `matches_runtime` fail with exit 101. Editing only its runtime expectation then makes the test pass with both crates `Fresh`. Each verdict is compared with plain Cargo using a new target.

After a passing build, the probe renames the member directory without changing either manifest. Plain Cargo must report the missing member manifest (101); Kiri must refuse unavailable locked workspace metadata (1) before selecting any target. Neither may run the old test. Renaming the directory back must let the named test run and pass on the original retained target. This checks native retained-target behavior, not restoration on an empty runner.

## Regular CI checks (no SDK or credentials)

Use a clean checkout of the revision under test on a non-root Linux ARM64 GNU runner with a native C compiler/linker. Provide the [pinned Rust toolchain](../rust-toolchain.toml) for `aarch64-unknown-linux-gnu`, including rustfmt and Clippy. Use a clean Cargo environment: no compiler wrappers, target runners or lint overrides. The locked crates must already be available in the runner's Cargo home or through a configured offline directory source.

From the checkout root:

```sh
# Use the actual toolchain directory, not rustup's proxy directory.
export RUST_BIN=/opt/rust/bin  # adjust to the pinned toolchain; Python 3.11+ reads the pin
export PATH="$RUST_BIN:/usr/bin:/bin"
CARGO_TARGET_DIR=$(mktemp -d)
export CARGO_TARGET_DIR
./scripts/check-linux-arm64.sh
```

The [entrypoint](../scripts/check-linux-arm64.sh) checks formatting without writing. It follows Cargo targets and their modules; the `.rs` files in `src/execution/fixture/` and `src/execution/graph/fixture/` are **byte inputs** to actions, not formatter targets. It then runs Clippy (`-D warnings`) and non-ignored tests with `--locked --offline --all-targets` in **three separate configurations**: default, `remote-execution`, `offline-proof`. Combining the features would disable the live-driver code in the remote-execution build. A missing component, uncached dependency or failing check stops the gate; don't narrow the matrix to get a pass.

Retain the checkout commit, tool versions, exit status and test summaries (including ignored counts). The script neither installs tools nor provisions a runner. Cargo's `--offline` is not a network sandbox: use a credential-free, network-isolated runner. A pass isn't a release build, a live service trial or an SDK proof.

### Tests outside this gate

Cargo reports `#[ignore]` tests but does not execute them by default. Don't count them as passes or enable them all on the regular runner:

- The [checkout test](checkout.md#qualification) needs an unconfigured user account and no Kiri runner policy. The [Cargo invalidation test](learn.md) needs an isolated runner with `RUST_BIN` and a native linker. Neither needs a mounted SDK.
- The `offline-proof` cache experiments and `native-wrapper` gate below use separate runner setups. Provision any privileged mounts or operator-owned policy **beforehand**; run the tests themselves unprivileged. The regular matrix does not enable `native-wrapper`; the pinned ARM64 CI job runs that binary's unit tests as a separate step, but not the two integration suites.
- The `remote-execution` tests exercise client behavior, not a worker. Live [execution](rustc-execution.md) and [shared storage](native-buildbarn.md) require separately authorized services, identities and server evidence.

On an unconfigured, non-root Linux host with the pinned toolchain first on `PATH`, run the same checkout oracle as hosted CI:

```sh
cargo test --locked --offline --test checkout_oracle checkout_input_mutations_match_clean_cargo -- --exact --ignored
```

Require one passing test, not zero selected. Each plain Cargo control starts with an empty target. The oracle checks every named verdict and a new execution witness per test. It distinguishes a retained Cargo target across feature/profile switches from Kiri's temporary uncached targets for included text and build-script inputs. It does **not** qualify the native compiler cache; that requires the SDK gate below.

## Run the local cache experiment

The [integration test](../tests/offline.rs) builds a three-crate workspace, removes the intermediate libraries from the cache and runs the tests again in a fresh process. The second run must pass with one lookup, two object reads and no compilation. Then the test changes a dependency so the assertion must fail. It also checks that Kiri rejects missing or corrupt artifacts.

**This test needs a custom Linux environment.** Prepare a [local SDK](sdk-build.md) from verified inputs. If you have only a checkout, stop after the regular tests above.

The [sandbox code](../src/policy.rs) currently expects:

- A non-root Linux ARM64 user who can run `/usr/bin/bwrap` (bubblewrap) with unprivileged user namespaces.
- A read-only SquashFS image mounted at `/opt/gl-hermetic/sdk` with no nested mounts. Inside it, provide Rust under `/opt/rust`, vendored crates under `/opt/vendor`, the system tools and libraries needed to compile and link, and empty `/src`, `/target`, `/tmp`, `/pilot`, `/dev` and `/proc` directories. The vendor fixture requires `itoa` 1.0.19 in the SDK.
- An independently verified SHA-256 digest for that SDK. Kiri checks the mount layout but doesn't verify that the supplied digest belongs to the mounted image.

**Ubuntu 24.04: `SDK host probe failed`.** If the first bubblewrap error is `bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted`, the sandbox could not bring up its private loopback interface. The cache and fixture tests have not run yet. Check the kernel audit log for an AppArmor denial for `bwrap` at the same time. Use a runner approved for unprivileged user and network namespaces; do not disable AppArmor or the system-wide user-namespace restriction to make the test pass.

In the ARM64 qualification of `configured_source_is_preserved_and_bound`, the stock host refused at this step. On the configured test host, the same release CLI and test executable, without a rebuild, passed the exact test against the same read-only SDK. That result qualifies the cache check on the configured host, not sandbox support on every Ubuntu installation.

For the Rust 1.94 launcher regression, use an SDK with Cargo and rustc 1.94.0 and `/bin/bash`. The `compiler_watch_preserves_cargos_hyphenated_binary_path` test runs a helper using the path Cargo supplied at compile time, both after a build and on a fresh reader hit.

With that environment ready, set `KIRI_PROOF_SDK` to the verified digest and run:

```sh
cargo test --locked --offline --features offline-proof --test offline -- --ignored --nocapture
```

Require all ignored tests in `tests/offline.rs` to run and pass. In particular, `no_fail_fast_is_a_fresh_harness_policy` checks that `test --tests --no-fail-fast` runs the next harness after a failed test, even on a reader hit, without turning the final verdict green. Without the flag Kiri still stops at the first failed harness. Replay treats exec failures and signal-like exits (126 and higher) as fatal rather than ordinary test verdicts. The flag does not change sandbox permissions. `offline-proof` uses a local disk cache and synthetic build stamps. It needs no credentials.

## Try a shared cache

The default binary uses the [Remote Execution API](https://github.com/bazelbuild/remote-apis) for **storage only**. You can supply your own compatible cache. You don't need execution workers, Bazel or reclient.

In addition to the sandbox above, the client expects root-owned configuration in `/etc/gl-hermetic/kiri`: `policy.json`, `ca.pem`, `client.pem` and `client.key`. Keep the private key readable only by root and the intended client role. Use separate client identities and enforce read-only access for readers on the server. Never put credentials in the checkout or SDK.

The [policy definition](../src/policy.rs) requires:

- `endpoint` (HTTPS gRPC URL), `domain` (TLS hostname), `scope` (cache instance ending in `/cargo-demand`) and `role` (`writer` or `reader`).
- `source` (absolute path to a clean, immutable source export with `Cargo.toml` and `Cargo.lock`, without `.git`, `.cargo`, `target` or symlinks), `commit` (full Git object ID), `epoch` (commit time in Unix seconds), `sdk_sha256` and `jobs` (1–64).

The policy selects the source, not your working directory. With matching source and SDK on both machines, run the following first on the writer and then on a fresh reader:

```sh
cargo kiri test --workspace --tests
```

Make sure `cargo-kiri` is on `PATH`. Compare both runs with `cargo kiri test --workspace --tests --kiri-control` on the writer. Check that the reader actually hit the cache, compiled nothing and ran the same tests with the same results. A matching exit code alone isn't enough.

See [cache and trust](cache.md) for the security model, [performance](performance.md) for timing comparisons and [results](results.md) for what has actually passed.

## Native compiler cache gate

Use an isolated, unprivileged Linux ARM64 runner with the verified SDK above, `SDK_SHA256` set to its SHA-256 and `RUST_BIN` pointing to the verified native toolchain bin directory, native linker, bubblewrap, `/usr/bin/python3` for the post-exec signal probe, POSIX ACL xattrs and `flock`. Run the following separately from the other feature modes:

```sh
cargo test --locked --offline --features native-wrapper --bin kiri-rustc-wrapper
cargo test --locked --offline --features native-wrapper --test native_wrapper -- --include-ignored --test-threads=1
cargo test --locked --offline --features native-wrapper --test native_cache -- --ignored --test-threads=1
```

The [fixture](../tests/native_cache.rs) requires actual cache evidence, changed inputs, a fresh failing test and safe fallback on corruption. A successful Cargo exit alone is insufficient.

## Operator boundary

Keep client identities outside the build sandbox. Verify producer and read-only consumer permissions independently at the server. See [storage qualification](native-buildbarn.md) and [the separate execution trial](rustc-execution.md).
