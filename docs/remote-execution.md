# Remote building

Kiri can compile what isn't stored yet on remote workers, and run build scripts there with the C compilers they start. It is one switch on top of a shared store:

```sh
export KIRI_STORE_URL=grpc://build.example:50051
export KIRI_REMOTE=on
kiri test
```

The service has to speak the standard [Remote Execution API](https://github.com/bazelbuild/remote-apis) with both a cache and workers, as [NativeLink](https://github.com/TraceMachina/nativelink) and [Buildbarn](https://github.com/buildbarn) do. Kiri uses nothing that belongs to one of them. Set `KIRI_STORE_INSTANCE` if the service has a named instance.

A service can have several kinds of workers and choose them by platform properties. Their names and values are the service's own, so ask whoever runs it, and name them all:

```sh
export KIRI_REMOTE_PLATFORM=OSFamily=linux,cpu=x86_64
```

They only say where a command runs. They are in no key, so everybody shares the results.

## What happens

Nothing about the build changes except where rustc and build scripts run. Kiri looks a command up as always. If it isn't stored, the command and its inputs go to a worker, and the result is stored under **the same key as a local run**. So what a worker built, a laptop without remote building restores, and the reverse. That holds for libraries, proc macros, programs, tests, Clippy and what build scripts print and leave in `OUT_DIR`.

- **Your toolchain goes along.** The compiler, the linker and the libraries it needs are inputs, uploaded once, so workers need neither Rust nor a C compiler. Those, the files of a package's folder, hidden ones too, what its build script made, and the libraries it uses with their sources are sent to the build service and kept in its store. So is any other file that a compile or a build script opens. If a script looked for something that the worker lacked, it runs again, and then the worker also gets the names of the files, without contents, in the folders below `/usr` and `/lib` that the script has looked into: with them it can end a run that can no longer count. The first time that a script needs a C compiler, all headers go along that the compiler finds by itself, such as `/usr/include`. A file outside the workspace and the target folder is not sent if only you can read it, or if it is in a folder that is closed to others, and one in a `.git` folder never is, nor are [Cargo's credentials](runner-rollout.md#remote-workers). Workers do need the same operating system and processor type as your machine. They must also allow unprivileged user namespaces, so that a command runs at the paths it has on your machine; that is what makes the results the same. For now that means Linux; on macOS Kiri says so in one line and builds on your machine.
- **Every result comes back.** Kiri downloads what a worker made, so the target directory is the same as after a local build. A large program or test comes in packed pieces, because a service can be slow with a large file. It sends a file only when the store doesn't have it. A large program stays there in the pieces that the worker left, and everybody who uses the store gets it from those. A version of Kiri from before this builds such a program itself. The files get the modes that your umask gives them. Results that a worker stored with an earlier version keep the modes that they were stored with.
- **What can't run there runs here.** The [runner guide](runner-rollout.md#remote-workers) lists it. Kiri watches what a compile asks the worker, and compares it with your machine. If the answer may be another one, if Kiri doesn't know the question, or if the service fails, the compile runs on your machine. Remote building never fails a build that would work locally. If your linker is a shell script around the real one, everything that links is compiled here: name the real one and pass its options to rustc as `-C link-arg=…` instead.
- **An error is checked here.** A compile that fails on a worker runs once more on your machine, because the worker may only have lacked something. So a mistake in your code takes both runs before you see it.
- **Your variables stay on your machine.** A worker gets the values of these only, because the service keeps them: what Cargo sets for a compile (`CARGO_PKG_*`, `CARGO_MANIFEST_*`, `OUT_DIR` and so on), `cargo::rustc-env` of the package's build script, what rustc, Clippy and the linker read (`RUSTC_*`, `CLIPPY_*`, `LIBRARY_PATH` and so on), and `CI`, `HOME`, `LANG`, `LC_*`, `LD_LIBRARY_PATH`, `PATH` and `TMPDIR`. If it asks for one that the project itself sets, in `[env]` of its `.cargo/config.toml`, it is started again with that. So it is for one that tells a build or a session apart and is no secret, such as `TARGET` or `USER`. A compile that asks for any other variable that is set runs on your machine.
- **A build script gets a few more.** What Cargo sets for it (`TARGET`, `NUM_JOBS`, `DEP_*` and so on), and the names that C tools read, such as `CPATH`, `CC` and `CFLAGS`, with the target or without: `CFLAGS_x86_64_unknown_linux_gnu`, but not `CC_TOKEN`. Also those that describe a session or Cargo's settings and are no secret, such as `TERM`, `USER` or `CARGO_HOME`, because every shell reads them. If it asks for any other one that is set, or if nobody can tell what it asks for, it runs on your machine. That is so for a shell script and whatever else reads all variables at once. So the fewer variables of your own are set, the more scripts run on workers.
- **Interruptions are repaired.** After a dropped connection Kiri picks up the running command again. If the store has thrown an input away, Kiri sends it again.

## How many at once

Cargo starts as many commands at once as your machine has processors, and counts one that waits for a worker like one that runs. So with workers `kiri` tells Cargo to start more: 48, or twice your processors if that is more. If you name a number, yours counts, wherever Cargo looks for one: `-j`, `--config build.jobs=…`, `CARGO_BUILD_JOBS` or `build.jobs` in a configuration file. With many workers a higher one can help:

```sh
kiri build -j 200
```

What runs on your machine after all takes turns, so that never more run than it has processors, also when the service is down. `kiri build`, `check`, `clippy`, `test`, `run` and `bench` do this. For other commands, such as `kiri nextest run`, and with `RUSTC_WRAPPER=kiri` alone, set `CARGO_BUILD_JOBS` yourself; the turns are the same.

Tests run on your machine, started by Cargo, whether or not their programs were built remotely.

## When it helps

Remote workers help when there is more to compile at once than your machine has cores for: a first build, a change to a library that many crates use, or a small client. They don't make a single large crate compile faster, and an edit in one crate may finish sooner locally. The [results](results.md#a-small-client-with-workers-on-another-machine) have both cases.

Leave incremental compilation on, as Cargo has it for development builds. A worker then goes on from [the state of the most similar sources](cache.md#incremental-builds) that the store has, and your machine neither loads nor sends any of it.

With NativeLink, set `tcp_nodelay: true` on the listener that clients connect to. It is off by default, and small reads can then wait about 40 ms each.

NativeLink also has a `read_buffer_size` for each `filesystem` store. It is 32 KB by default. With `read_buffer_size: 1048576` a file of 832 MB came back in 0.7 s and not in 6.7 s, measured once with the store in memory.
