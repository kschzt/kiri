# Downstream install gate

Run this gate on a clean candidate commit of [kschzt/kiri](https://github.com/kschzt/kiri), before treating the default `cargo-kiri` package as installable. It does not publish anything or require a registry release.

## Linux handoff

Use an unprivileged native Linux user with a C linker, standard GNU tools, no ancestor Cargo configuration, and no `/etc/gl-hermetic/kiri` runner policy. Supply the real `bin` of the native toolchain pinned in `rust-toolchain.toml` (not a rustup proxy directory). The registry index and compressed crate cache under `CARGO_HOME` must already contain the locked dependencies, including those Cargo needs for packaging. Prefer a small dedicated seed. Allow space in `/tmp` for its copy and a release build.

```sh
RUST_BIN=/absolute/path/to/pinned-toolchain/bin \
CARGO_HOME=/absolute/path/to/prefetched-cargo-home \
  ./scripts/check-release-install.sh
```

The script packages the clean checkout with `cargo package --locked --offline`. Instead of Cargo's in-place package verification, it unpacks the resulting `.crate`, requires its `Cargo.lock`, and runs `cargo install --locked --offline --path` against that directory, with a separate install root and empty build target. The build receives a private home and a copy of the registry index and crate archives, not the operator's Cargo configuration or installed programs. The consumer gets another empty Cargo home. Its PATH contains only the installation, host Rust tools and system bins, not checkout tools.

The staged default install contains `kiri`, `cargo-kiri`, and `kiri-session-rustc`. For an unmanaged native Unix build or test, `kiri` also works as a single pinned executable with the workspace-selected Cargo on PATH. It creates a private invocation name pointing to itself for Cargo’s compiler requests. No sibling wrapper lookup is needed. Separately provisioned development issuers retain their own driver and wrapper pins. The [front-door probe](../scripts/check-session-frontdoors.sh) checks both entry points against stock Cargo: ordered filters, fresh passing and failing tests, exit 101, and use of the exact entry executable as the session adapter. The [CLI test](../tests/cli.rs) covers help, version, refusals and unchanged Cargo arguments, output and exit status. Only a configured runner prints a `KIRI {"outcome":"failed",…}` line on failure; elsewhere Kiri prints a `kiri:` sentence, or nothing if Cargo already reported the failure. An unmanaged native invocation does not acquire remote or writer authority simply by installing these binaries.

For a managed Linux runner, build and pin the `managed-runner` feature rather than relying on the presence of configuration files to distinguish it from a developer checkout. This compile-time choice prevents missing or unreadable policy from switching a managed job to native execution. Replacing a managed installation with an unmanaged developer package is not a supported upgrade or rollback.

Acceptance also requires all three independent `cargo kiri local` invocations in a new dependency-free project:

| Runtime file | Target selection | Required test evidence |
| --- | --- | --- |
| `pass` | cold | `runtime_input` passes; exit 0 |
| `fail` | retained, Cargo reports `Fresh installprobe` | the same named test fails; exit 101 |
| `pass` | retained, Cargo reports `Fresh installprobe` | the named test passes again; exit 0 |

Only the runtime file changes. A retained directory, zero selected tests, or an unrelated Cargo error cannot substitute for the expected verdict. Keep the command output and exit status with the candidate commit. The gate removes its own `mktemp` tree on exit or handled interruption; it does not clean the checkout, seed cache or other builds.

**Existing private targets:** the install gate starts empty; it is not an upgrade test. For default `cargo kiri local` (without `--cargo-owned`), the separate [toolchain-switch probe](../scripts/check-toolchain-switch.sh) models an idle `host-v1-*` target beside the current namespace. The expected first run compiles into a new `host-v2-*` directory without adopting or deleting the older target. An unchanged repeat is `Fresh`. Changing rustc selects another cold target; switching rustc back can reuse the original one. This checks namespace isolation, not migration between released binaries or compatibility of shared-cache records. Do not rename an old target to make it look current.

**Scope:** this is a maintainer check, not an installation guide; to install Kiri from source, see the [README](../README.md#try-it-locally-on-linux-or-macos). It establishes archive completeness, locked installation and host-local behavior for the tested toolchain. It does not prove a shared SDK, hermetic execution, cross-machine reuse, registry publication or licensing readiness. Use the separate [SDK build](sdk-build.md) and [qualification](qualification.md) procedures for their respective claims.
