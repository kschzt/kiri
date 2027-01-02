# Operating a shared store

A shared store is any service that speaks the [Remote Execution API](https://github.com/bazelbuild/remote-apis). Its action cache holds small entries, its content-addressable store (CAS) the files. Kiri needs nothing else from it: no workers, no plug-in, no database of its own. This page helps you to choose a machine and to know what to expect.

The numbers come from [NativeLink](https://github.com/TraceMachina/nativelink) 1.10.0 and four public projects, measured on 24 December 2026 with Kiri [`be2f11c`](https://github.com/kschzt/kiri/commit/be2f11c). Your project will differ: measure one build of your own and use the same rules.

## What a build sends and receives

Megabytes on the wire, uncompressed / [compressed](cache.md#local-and-shared-stores). One build each, always with an empty target folder and an empty local store.

**In CI,** with `CI` set, so without compiler state:

| Project | First build, sent | Same source again, received | Leaf edit, received | sent | Deep edit, received | sent |
|---|---:|---:|---:|---:|---:|---:|
| ripgrep | 266 / 74 | 265 / 68 | 215 / 56 | 1 / 1 | 208 / 54 | 7 / 3 |
| helix | 1,954 / 453 | 1,953 / 422 | 1,205 / 309 | 1 / 1 | 957 / 265 | 565 / 77 |
| ruff | 1,978 / 554 | 1,976 / 481 | 1,595 / 404 | 215 / 41 | 1,462 / 372 | 334 / 72 |
| bevy | 7,947 / 1,389 | 7,944 / 1,298 | 6,118 / 1,021 | 1 / 1 | 3,010 / 668 | 3,109 / 370 |

**On developers' machines,** where Cargo compiles your own crates incrementally and Kiri stores their state too:

| Project | First build, sent | Same source again, received | Leaf edit, received | sent | Deep edit, received | sent |
|---|---:|---:|---:|---:|---:|---:|
| ripgrep | 296 / 104 | 278 / 71 | 242 / 76 | 1 / 1 | 234 / 73 | 8 / 3 |
| helix | 2,585 / 860 | 2,250 / 473 | 1,456 / 480 | 458 / 53 | 1,284 / 604 | 807 / 120 |
| ruff | 2,420 / 988 | 1,986 / 482 | 1,845 / 648 | 220 / 43 | 1,881 / 790 | 343 / 74 |
| bevy | 11,308 / 3,496 | 9,517 / 1,560 | 7,432 / 1,231 | 1 / 1 | 4,783 / 2,434 | 4,412 / 602 |

What to take from this:

- **A new machine receives about as much as a first build sends:** roughly the size of the target folder.
- **An edit sends little and receives nearly everything,** because a new machine needs all that did not change.
- **The deeper the edit, the more is sent.** bevy sent 3 to 4 GB after one line at the bottom of the project, since 53 commands ran again.
- **A real edit sends more than a leaf edit here.** Ours adds an unused function. Where that left a program exactly as it was, nothing new was sent.
- **State adds 10 to 40 % to the first build,** uncompressed.
- **Compression saves 70 to 85 %** where no state is involved.

To see your own numbers, look at the network counters of the server before and after one build.

## How large a machine

**Disk** decides what is restored. Take the size of a first build and add, for every build after an edit, what it sends. Then multiply by what differs between your builds: each compiler version, profile, target platform and set of flags has results of its own, and so does each place where your own crates are built.

> room = (first build × kinds of builds) + (sent after an edit × builds in the time you want to look back)

A week is a good start. Compiler state is part of it if your machines build incrementally: a server keeps up to sixteen states of each of your larger crates for each kind of build.

NativeLink keeps files as they are, also when they [travel compressed](cache.md#local-and-shared-stores). Only state is packed before it is sent.

**Network:** a new machine receives nearly the whole build at once, and the build waits for it. Divide what is received by the speed of the line: that is the least a restored build can take. Put the store near the machines that build.

**Processor and memory:** NativeLink needed little. Sending bevy's 8 GB took 13 s of processor time, 33 s compressed, and at most 250 MB of memory in any of these builds. So the disk and the line are full long before a few cores are. Compression changes that: plan about 4 s of one core for each GB sent.

**The action cache** is small: the entries of three bevy builds took 0.1 MB. Give it a limit of its own that it never reaches, such as 1 GB. An entry that is dropped makes its files useless, even if they are still there.

## Settings for NativeLink

- `tcp_nodelay: true` on the listener. Without it, small answers can wait about 40 ms each.
- `remote_cache_compression: true` in the instance's `capabilities`, if the line is slow or metered. It saves most of the traffic and costs the server two to three times the processor time.
- An `eviction_policy` with `max_bytes` for both stores, and no limit by age.
- Think twice before an `existence_cache`. It answers for the store below, which then doesn't notice that something is still in use.
- **If NativeLink also runs workers:** leave `fast_direction` of the worker's `fast_slow` store at its default, `both`. With `get`, a worker downloads again what it made itself. Before the link of a large program, laying out the inputs took 1.29 s with it instead of 0.14 s, in [one round](results.md#compared-with-bazel).
- **A worker's own files can be in memory,** if it has enough: the worker's `filesystem` store and its `work_directory` on one `tmpfs`. NativeLink forces each new file there to the disk. A build of nativelink from scratch took 104.9 s instead of 108.9 s, and edits became 0.1 to 0.8 s faster. The worker's files took [4.7 GB](results.md#the-edits-again-with-a-later-version) for that one project, in a store that started empty. Give the store a `max_bytes` well below the size of the `tmpfs`, as the work folder needs room too.

A configuration with both stores on one disk:

```json5
{
  stores: [
    { name: "AC", filesystem: { content_path: "/srv/kiri/ac", temp_path: "/srv/kiri/ac-tmp", eviction_policy: { max_bytes: 1000000000 } } },
    { name: "CAS", filesystem: { content_path: "/srv/kiri/cas", temp_path: "/srv/kiri/cas-tmp", eviction_policy: { max_bytes: 500000000000 } } },
  ],
  servers: [{
    listener: { http: { socket_address: "0.0.0.0:50051", tcp_nodelay: true } },
    services: {
      ac: [{ instance_name: "main", ac_store: "AC" }],
      cas: [{ instance_name: "main", cas_store: "CAS" }],
      bytestream: [{ instance_name: "main", cas_store: "CAS" }],
      capabilities: [{ instance_name: "main" }],
    },
  }],
}
```

With an instance name, set `KIRI_STORE_INSTANCE=main` as well.

## How long to keep things

Let size decide, not age. Dependencies are the oldest files in a store and the most useful: every new machine reads them. A server that drops what was unused the longest keeps them by itself.

- **Results** are worth keeping as long as somebody builds that source: the main branch, open branches, a release that is still maintained. Older ones go by themselves.
- **Compiler state** is only read when a crate is compiled, so on its own it would look unused. That is why Kiri asks for the state of every crate whose result it takes from the server, which counts as a use. Of each command it keeps at most sixteen states and replaces the oldest.
- **Nothing has to be cleaned up** after a branch is deleted or a compiler is updated. Its results are no longer used and go first.

You can empty the store at any time. The next builds compile and fill it again.

## When it is full

The server drops something, and whoever wanted it has a miss. An entry whose files are partly gone is a miss too: Kiri checks that everything is there before it uses any of it. Then the command runs and is stored again.

**A store that is too small for one build is worth nothing.** We gave the server room for half of a first build and built the same source three times, each on an empty machine. In helix nothing was restored, in ripgrep 1 and 3 of 63 commands. What a build stores last pushes out what the next one needs first. The builds were correct and took about as long as filling an empty store.

You notice a store that is too small by builds of unchanged source that compile, and by many `state_not_loaded` events with `no store has it` or `part of it is gone`. [Troubleshooting](troubleshooting.md) shows how to see them.

## When it is slow or down

No build fails because of the store. Kiri gives it up when nothing has moved on the connection for 3 seconds, or for 30 seconds while something is being sent. Then the build goes on with the local store and the compiler. In the background Kiri asks the server again, less often after each failure, and uses it once it answers. A server that is only slow stays in use. A command that is [made sooner than fetched](architecture.md#the-hint) runs, if Kiri knows from an earlier build how long that takes.

Builds with `CI` set and an empty target folder, three rounds, medians:

| | ripgrep | helix |
|---|---:|---:|
| Plain Cargo | 3.6 s | 19.7 s |
| Nobody listens at the address | 3.9 s | 20.7 s |
| The server takes connections and never answers | 6.8 s | 23.8 s |
| The connection breaks after 8 s, for good | – | 24.7 s |

ripgrep was done before its connection broke. For comparison, filling a healthy server took 24.9 s in helix (one build): it is that work, more than the lost server, that shows in the last row. The server ran on the same machine and shared its processors.

What Kiri wants to store while the server is away doesn't reach it, and isn't sent later. It is in the local store of that machine. The next machine that needs it compiles it and stores it on the server.

Restarting or updating the server needs no announcement: a build that runs meanwhile has misses.

## Who can use it

Whoever can write to the store decides what the others run, because a restored build script or test is a program. Share it among people and machines that trust each other, and control access where the server runs. Kiri has no roles or permissions.
