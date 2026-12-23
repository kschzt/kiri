# Upstream Rust compatibility watch

**Upstream Rust compatibility** runs daily at 05:23 UTC and on manual dispatch. To start it by hand, use Actions → Upstream Rust compatibility → Run workflow (or `gh workflow run upstream-rust.yml --ref main`). Each channel gets a standard GitHub-hosted `ubuntu-24.04` x64 runner. There is no push or PR trigger; do not make these moving-channel results required checks.

Read the job summary for each of stable, beta and nightly. Each job asks two separate questions:

1. Can that channel's Cargo and rustc compile the default `cargo-kiri` binary from this revision with the committed lockfile?
2. Can Kiri **built with the repository's pinned stable toolchain** drive that channel's actual Cargo and rustc? `scripts/check-upstream-rust.sh` builds the existing `tests/checkout.rs` qualification and its Kiri binary with the pin, then launches the suite with the channel's concrete toolchain bin directory first on PATH. It requires the named ignored test to run and pass, not just a zero exit status.

The runtime fixture is a dependency-free package in an unconfigured temporary checkout. It requires a cold run followed by `local retained` and Cargo's `Fresh diskprobe`. Adding a runtime failure marker without editing the sources must then yield status 101 from the retained target: Kiri may reuse the compiled test, not its verdict. See [private disk targets](checkout.md) for what this does and does not qualify.

The two checks report real failures independently after channel installation. For triage, keep the run URL, checkout SHA, failing step and verbose Cargo/rustc versions from its logs; a setup failure or skipped probe is not a compatibility verdict. No issue is filed automatically. The workflow has read-only repository access, uses no secrets, and needs neither a benchmark SDK nor a worker. It does not change the release pin, MSRV or ordinary CI.
