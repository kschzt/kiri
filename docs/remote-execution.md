# Remote execution with `kiri-re`

`kiri-re cargo` runs your own Cargo and turns each rustc invocation, including its link, and each build script into one remote action. Nothing falls back to the client: an action that can't run on a worker fails the build. This is a Linux experiment, not part of a release.

```sh
cargo build --locked --release --features remote-execution --bin kiri-re
export KIRI_RE_ENDPOINT=http://127.0.0.1:50051
export KIRI_RE_TOOLCHAIN=/opt/rust              # where every worker has the same Rust toolchain
/path/to/kiri-re cargo build --workspace
```

Products go to `target/kiri-re`. Only executables and other final products are downloaded; libraries and build-script outputs there are placeholders naming objects in remote storage. Don't point plain Cargo at that directory. If the service evicts an object, remove the directory and rebuild.

| Variable | Purpose |
|---|---|
| `KIRI_RE_INSTANCE` | REAPI instance name. Default `main`. |
| `KIRI_RE_SALT` | Separates action-cache entries, for example to measure a cold build. |
| `KIRI_RE_INPUTS` | Colon-separated directories, such as a C toolchain. Each is sent whole with any action that names a path inside it. Don't change them during a build. |

**Repeat builds.** With NativeLink, set `tcp_nodelay: true` on the client-facing HTTP listener. It is off by default, and each small read can then wait about 40 ms for a delayed TCP acknowledgement.

**What an action sees.** Its package directory without `.git`, the outputs of its dependencies, any build-script output directory it is given, and the variables Cargo sets. If rustc's dep-info or a script's `rerun-if-env-changed` says it read another variable you have set, the action runs again with that variable.

**Known limits:**

- Reading files outside the package directory fails. Reading an undeclared environment variable, or `.git`, sees nothing and can silently give a different result from plain Cargo.
- The worker's C compiler, linker, system libraries and Rust toolchain are not part of the action key beyond a `rustc -vV` comparison. Use a separate salt or instance for each worker image.
- Actions contain the absolute checkout, target and Cargo home paths, so clients share results only when those match.
- C code that uses `__FILE__` records a per-action worker path, so native objects can differ between executions.
- Doctests fail: `cargo test` compiles them on the client, against placeholders. Use `--no-run`, `--lib`, `--bins` or `--tests`. Set `CARGO_TARGET_DIR` rather than passing `--target-dir`.
- The connection is unencrypted and unauthenticated. Dependents wait for a whole library, not just its metadata.

Each action's kind, digest, worker, timing and cache status is appended to `target/kiri-re/.kiri/log.jsonl`. To check the path against your own service, run `cargo test --features remote-execution --test remote_cargo -- --ignored` with the two variables above set.
