# Contributing to Kiri

The most useful report is a small project where Kiri and Cargo disagree: the edit you made, what Cargo did and what Kiri did. Contributions are licensed under the project's [MIT License](LICENSE). Working on the code, with or without an agent, starts with [AGENTS.md](AGENTS.md).

## Find the code

[How Kiri builds a result](docs/architecture.md) explains the parts and how to add one, and the [principles](docs/principles.md) what we review by.

| What must stay true | Where it is decided | Test to start with |
| --- | --- | --- |
| A changed input is a miss. | `reads` of each kind in [`src/worker/kinds`](src/worker/kinds), and [`digest.rs`](src/worker/digest.rs) | [`combined_runner.py`](tests/controls/combined_runner.py), [`script_runs.py`](tests/controls/script_runs.py), [`doctests.py`](tests/controls/doctests.py), [`host_links.py`](tests/controls/host_links.py) |
| A whole request that is restored is what Cargo would find fresh. | [`whole.rs`](src/worker/kinds/whole.rs), [`outside.rs`](src/worker/outside.rs) | [`whole_request.py`](tests/controls/whole_request.py) |
| An entry that is missing or damaged means a normal build. | [`pipeline.rs`](src/worker/pipeline.rs), [`store.rs`](src/worker/store.rs) | [`combined_runner.py`](tests/controls/combined_runner.py) |
| A result is findable only after its files are stored. | [`Remote::publish_files`](src/remote.rs) | [`transport_tests.rs`](src/remote/transport_tests.rs) |
| A worker's result is what this machine would have made. | [`worker/remote.rs`](src/worker/remote.rs), [`watch.rs`](src/worker/remote/watch.rs) | [`remote_runs.py`](tests/controls/remote_runs.py) and [`remote_scripts.py`](tests/controls/remote_scripts.py), on Linux with [NativeLink](tests/controls/nativelink.sh), and [`workers_elsewhere.py`](tests/controls/workers_elsewhere.py) with Podman |

## Run the checks

On x86-64 or ARM64 Linux, or a Mac with Apple Silicon, with rustup, which installs the [pinned toolchain](rust-toolchain.toml). The oldest supported Rust is 1.94.

```sh
cargo fetch --locked
cargo test --locked --offline --all-targets
cargo test --locked --offline --all-targets --features runner-worker
cargo clippy --locked --offline --all-targets --features runner-worker -- -D warnings
```

If you changed the worker, also run the controls above on a release build. Each takes the worker and the toolchain's `bin` directory, compares real builds with plain Cargo, and fails if nothing is restored:

```sh
cargo build --locked --release --features runner-worker --bin kiri-build-worker
python3 -I tests/controls/combined_runner.py target/release/kiri-build-worker "$(rustc --print sysroot)/bin"
```

## Report a problem

In a [public issue](https://github.com/kschzt/kiri/issues), give the version (`kiri --version`) or the revision that you built, operating system and architecture, `rustc -vV`, the command, the input you changed, and what was kept between the two builds. For something slow, give the times with plain Cargo too, once with an empty target and once with a warm one.

Leave out private source, paths, credentials and full environment dumps. Please don't put details of an exploitable vulnerability in a public issue.

## Updating Rust

`rust-toolchain.toml` pins an exact stable release. Move it with one PR per release, never to a floating channel. The minimum version in `Cargo.toml` changes separately. CI must pass with both versions on both architectures. A daily job [tries newer Rust channels](docs/upstream-rust.md).
