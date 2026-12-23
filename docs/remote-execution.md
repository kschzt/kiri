# Remote building

Kiri can compile what isn't stored yet on remote workers. It is one switch on top of a shared store:

```sh
export KIRI_STORE_URL=grpc://build.example:50051
export KIRI_REMOTE=on
kiri test
```

The service has to speak the standard [Remote Execution API](https://github.com/bazelbuild/remote-apis) with both a cache and workers, as [NativeLink](https://github.com/TraceMachina/nativelink) and [Buildbarn](https://github.com/buildbarn) do. Kiri uses nothing that belongs to one of them. Set `KIRI_STORE_INSTANCE` if the service has a named instance.

## What happens

Nothing about the build changes except where a compile runs. Kiri looks a command up as always. If it isn't stored, the command and its inputs go to a worker, and the result is stored under **the same key as a local run**. So what a worker built, a laptop without remote building restores, and the reverse.

- **Your toolchain goes along.** The compiler, the linker and the libraries it needs are inputs, uploaded once, so workers need neither Rust nor a C compiler. They do need the same operating system and processor type as your machine. For now that means Linux.
- **Every result comes back.** Kiri downloads what a worker made, so the target directory is the same as after a local build. It sends a file only when the store doesn't have it.
- **What can't run there runs here.** A few things always do; the [runner guide](runner-rollout.md#remote-workers) lists them. If a command needs something a worker doesn't have, or the service fails, the command runs on your machine. Remote building never fails a build that would work locally.
- **Interruptions are repaired.** After a dropped connection Kiri picks up the running command again. If the store has thrown an input away, Kiri sends it again or rebuilds it.

Tests run on your machine, started by Cargo, whether or not their programs were built remotely.

## When it helps

Remote workers help when there is more to compile at once than your machine has cores for: a first build, a change to a library that many crates use, or a small client. They don't make a single large crate compile faster, and an edit in one crate may finish sooner locally. The [results](results.md) have both cases.

With NativeLink, set `tcp_nodelay: true` on the listener that clients connect to. It is off by default, and small reads can then wait about 40 ms each.
