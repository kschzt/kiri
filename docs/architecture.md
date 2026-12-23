# How Kiri builds a result

Suppose you run `cargo kiri test` on a clean machine. You need the test programs and the files they read. You don't need to compile every library that goes into them again, and yesterday's passing verdict doesn't answer today's question.

So Kiri starts from what you asked for, and separates **producing programs** from **running them**. The first step can be reused. Your tests always run afresh.

It works the same for any Rust project, on a laptop or with remote workers.

## Who owns the build

`kiri test` and `cargo kiri test` are one program, and so are `kiri build` and any other Cargo command. It is the process you start, it is Cargo's parent, and it stays until Cargo ends. A second process beside it answers the requests, so that you get your prompt back while the last uploads finish. In CI, where the machine may disappear afterwards, `kiri` waits for them.

```text
You
 └─ kiri test …                      the session: owns the request until the verdict
      │
      ├─ Is the final result stored?  yes → restore the target folder first
      │
      └─ either way, your project's own Cargo, started once
               │
               ├─ Cargo finds A fresh → no request at all
               │
               ├─ Cargo wants B compiled → the wrapper asks the session
               │                             ├─ stored → restore the outputs
               │                             └─ not stored → run it, here or on a
               │                                 worker, and store it under the same key
               │
               ├─ Cargo wants C, which needs B → the same session, which knows B
               │
               └─ Cargo runs the tests, and you get its verdict
```

1. **Ask for the final result first.** One lookup covers the whole request. A hit restores the target folder: programs, libraries and Cargo's own records.
2. **Start Cargo once, always.** It is the project's own, unmodified Cargo with your command. After a hit it finds everything fresh, compiles nothing and starts the tests itself, with its own environment, order and output, so Kiri imitates nothing. After a miss this is the real build, not a planning run.
3. **What Cargo finds fresh costs nothing.** Only commands that Cargo wants to run become requests.
4. **Every request reaches the same session.** A command that uses a library need not look for that library's output again in a target folder that keeps changing. The session also holds what is slow to set up: store connections, digests already made, the identity of the compiler.
5. **Bytes move only where they are needed.** A local command gets a stable file. A remote one gets a digest, so nothing is downloaded only to be uploaded again.

A hit on the whole request has a price and a condition. The price: Cargo calls a unit fresh only if its output files exist, so the libraries are transferred too, although nobody compiles with them. That will be measured against restoring command by command. The condition: Cargo judges by file times. The key must cover everything Cargo would check, and restored files carry the time from before the key was made, so that an edit made since then is newer and is compiled.

Cargo owns resolution, features, profiles and scheduling. Kiri has no scheduler of its own and does not guess what Cargo would do.

Kiri can also be used as `RUSTC_WRAPPER` alone. That is the small case of the same design: each command makes its own short session, and there is no lookup for the whole request.

### Why a compiler wrapper alone asks too late

A wrapper sees a command only after the build system has decided to run it. By then every library before it has been restored, whether or not anyone needs it. Sending a whole build to a remote worker as one action asks early, but then one changed file repeats everything. Kiri asks early for the whole result, and after a miss asks again for each command.

The idea of avoiding work through knowledge of the build comes from [Siso](https://chromium.googlesource.com/build/+/refs/heads/main/siso/). Kiri needs no Ninja files, Bazel rules or extra daemon: Cargo remains the source of the commands.

## A single command

Every request goes through one sequence, written once in `src/worker/pipeline.rs`:

```text
selector ─ look up what the last run read ─ key ─ look up the result ─ install ─┐
   │ no answer from the local store, then the shared one                        │
   ▼                                                                            │
 before ─ run ─ collect ─────────────────────────────────── Cargo goes on ◄─────┘
                   │ later
                   ▼
                 reads ─ key ─ unchanged? ─ store the result, then the list that leads to it
```

There are two keys because the inputs are known only after a run. The **selector** covers what is known before: command, tools, working directory. It leads to the names of what the last run **read**. The **key** covers the present contents of those names.

`collect` takes hold of the outputs before Cargo continues. It keeps the finished files open rather than copying them, so it takes no time or space, and later steps, or deleting the target, cannot change what is stored. The rest is an `Upload`, a value that the session can queue; a lone wrapper publishes it from a child process.

The build comes first. A finished library is hashed at once, because the next compiles need its digest for their keys. Making the key of the finished command, and filling a local store, then only get the processor and disk time that nobody else wants (on Linux). The exchange with a shared store has normal priority: its time limits must measure the store, not a delay of Kiri's own.

Low priority isn't enough on a busy machine, because an idle thread slows down the one that shares its core. In a session, everything after the key therefore waits in the `Backlog` until Cargo has ended or most processors are idle. An edit in the meantime does no harm, since the key is made. Files that wait take up disk space even when they have been deleted, so they are stored at once when they come to a quarter of what is free. With a shared store nothing waits longer than ten seconds, because another machine may need the result. Two cases don't wait at all: with `CI` set, where the command waits for the store at its end anyway, and a wrapper without a session.

**An action** is a command whose result can be stored. `trait Action` lists what is particular to its kind:

| Kind | Stored files | What it read |
|---|---|---|
| `kinds/compile.rs`: library, macro, program | dep-info and what rustc made | dep-info and loaded crates; with macros or assembler includes, the package; when linking, the linker's own list, and where a library of the same name would be found first |
| `kinds/script_run.rs`: running a build script | `OUT_DIR` as one file | its `rerun-if-*` lines, or the package |

Cargo starts build scripts itself. After one was compiled or restored, `kinds/launcher.rs` puts a copy of Kiri in its place, so that the start reaches Kiri.

Cargo starts rustdoc itself too, and rustdoc starts the compiler of its own toolchain for each doctest. `kinds/doctest.rs` therefore takes rustdoc's place, and starts the real one from a folder that looks like the toolchain but has Kiri as `bin/rustc`. A doctest's compile is then rewritten into the form that `kinds/compile.rs` knows.

**An executor** is a function from a `Request` to a `Run`: the exit status and both streams, which Cargo has already seen. `executor.rs` has the local one. The key does not depend on which executor ran. One that cannot do the job says so before it has shown or left anything, and the next is tried; the local one is last. Remote workers need only the standard [Remote Execution API](https://github.com/bazelbuild/remote-apis).

**A `Request`** holds the program, arguments, directory and environment. **`Services`** holds what outlives a command. Nothing below `worker/mod.rs` looks at the process it runs in, because the session works on requests that came from other processes.

| File | Owns |
|---|---|
| `store.rs` | the local store, which is compressed, and the shared one; the entry format, time limits, skipping a store that does not answer |
| `limit.rs` | the size of Kiri's own local store, and what is deleted first |
| `backlog.rs` | when a session stores what a command made |
| `digest.rs` | the memory of file digests, and `key`, through which every selector and key is made |
| `events.rs` | the metrics file, and one `kiri:` line per Cargo run |
| `services.rs` | putting these together, and facts shared by one Cargo run |
| `stage.rs` | the files of one result, on their way to or from a store |
| `files.rs` | the files of a package, and noticing when they change |
| `toolchain.rs`, `linker.rs` | the identity of compilers, C tools and linkers; what a link read |
| `rustc.rs`, `depinfo.rs` | reading rustc's arguments and its dep-info |
| `processor.rs` | this machine's processor, for commands that ask for "native" code |
| `state.rs` | storing incremental state, and filling an empty state folder from a store |

`native_tool.rs` is a separate, optional helper for C compilers and does not use the pipeline.

## Rules

- **Kiri never changes what a command builds.** It may add only what it needs to observe the command, without changing the result. Optimization levels and incremental compilation are Cargo's to decide.
- **Never slower than Cargo alone.** What Cargo or rustc already has in the target directory is used where it is. Kiri loads something only when that is quicker than making it.
- **A cache problem is not a build problem.** A missing or damaged entry is a miss: build it. Exit status and messages are the command's own.
- **Ask of every key input which wrong result it prevents.** If two builds can differ in it and still make the same bytes, leave it out.
- **Ask of every setting whether an unknown project needs it.** If only one user's machines do, it goes. Never decide on a crate or package name.

## Adding something

- *A kind:* one file in `kinds/` that implements `Action`, and one line in `kinds::recognise`.
- *An executor:* one file with a function from `Request` to `Run`, tried before the local one.
- *Anything that goes into a key:* pass it through `digest::key`, paths included, and change the version string next to it.

More: [cache format](cache.md), [remote execution](remote-execution.md), [setting up runners](runner-rollout.md), [measured results](results.md).
