# Upstream Rust compatibility watch

**Upstream Rust compatibility** runs daily at 05:23 UTC and on manual dispatch. To start it by hand, use Actions → Upstream Rust compatibility → Run workflow (or `gh workflow run upstream-rust.yml --ref main`). Each channel gets a standard GitHub-hosted `ubuntu-24.04` x64 runner. There is no push or PR trigger; do not make these moving-channel results required checks.

Read the job summary for each of stable, beta and nightly. Each job asks two separate questions:

1. Can that channel's Cargo and rustc compile the default `cargo-kiri` binary from this revision with the committed lockfile?
2. Can Kiri **built with the repository's pinned toolchain** drive that channel's Cargo and rustc? `scripts/check-upstream-rust.sh` puts the channel's own `bin` directory first on `PATH` and builds and tests a small project with `kiri`. The check fails if no test ran. A test that is then made to fail, without editing the sources, must fail: Kiri may reuse the compiled test, not its verdict.

The two checks report real failures independently after channel installation. For triage, keep the run URL, checkout SHA, failing step and verbose Cargo/rustc versions from its logs; a setup failure or skipped probe is not a compatibility verdict. No issue is filed automatically. The workflow has read-only repository access, uses no secrets, and needs neither a benchmark SDK nor a worker. It does not change the release pin, MSRV or ordinary CI.
