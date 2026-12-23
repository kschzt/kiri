# Contributing to Kiri

A useful first report is a small example where Kiri and Cargo disagree: change one input so a test should fail, and show whether the restored executable still passes. Contributions to Kiri are licensed under the same [MIT License](LICENSE) as the project.

## Find the rule you're changing

| What must stay true | Where the decision is made | Test to start with |
| --- | --- | --- |
| A changed input must miss, and an entry that cannot be read or checked means a normal compile. | [The worker](src/bin/build_worker/runner.rs) | [`combined_runner.py`](tests/controls/combined_runner.py) |
| Don't advertise a result before its blobs are available. | [`Remote::publish_files`](src/remote.rs) | [`publication_has_one_missing_query_and_no_ac_after_partial_cas`](src/remote/transport_tests.rs) |
| A local target is a directory, not permission to skip Cargo. | [`checkout::run`](src/checkout.rs) | [`checkout_dirty_retained_and_fallback`](tests/checkout.rs) |

## Run the checks that fit your change

Use Linux ARM64 and the [pinned development toolchain](rust-toolchain.toml). The minimum supported Rust version stays at 1.94. From the repository root with rustup:

```sh
rustup show active-toolchain
cargo fetch --locked
cargo test --locked --offline --all-targets
cargo test --locked --offline --all-targets --features runner-worker
```

Only setup needs network access if the toolchain or crates aren't already available. These suites **skip ignored tests**. For `local`, also run the [checkout test](docs/checkout.md#qualification).

## Send a reproducible report

In a [public issue](https://github.com/kschzt/kiri/issues), include the revision, OS/architecture, toolchain, sanitized command, changed input, expected result and actual result. Say what persisted between processes: a Cargo target, a local artifact store or a shared cache. For a reuse change, include a case that must **not** hit and compare the verdict with uncached Cargo. For a speed claim, count the work removed and compare with retained-target Cargo as well as an empty target.

Use synthetic inputs. Don't post raw logs, environment dumps, private source, paths or credentials, or details of an exploitable vulnerability in a public issue.

## Updating Rust

Track releases of stable Rust, including patches. Compare `pkg.rustc.version` in the [official stable manifest](https://static.rust-lang.org/dist/channel-rust-stable.toml) to the exact channel in `rust-toolchain.toml`. Open one change per newer release, never switch the pin to a floating channel. Keep the minimum in `Cargo.toml` and the benchmark baseline independent.

Require both compatibility jobs on both architectures, strict linting on the new pin, and the compiler-switch check. That check keeps Cargo fixed while changing rustc, then switches back. Each compiler must build once and reuse only its own target. This checks local checkout partitioning.
