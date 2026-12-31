# How Kiri builds a result

Suppose you run `cargo kiri test` on a clean machine. You need the test programs and the files they read. You don't need to compile every library that goes into them again, and yesterday's passing verdict doesn't answer today's question.

So Kiri starts from what you asked for, and separates **producing programs** from **running them**. The first step can be reused. Your tests always run afresh.

It works the same for any Rust project, on a laptop or with remote workers.

## Who owns the build

`kiri test` and `cargo kiri test` are one program, and so are `kiri build` and any other Cargo command. It is the process you start, it is Cargo's parent, and it stays until Cargo ends. A second process beside it, the session, answers the requests, so that you get your prompt back while the last uploads finish. In CI, where the machine may disappear afterwards, `kiri` waits for them.

```text
You
 └─ kiri test …                      owns the request until the verdict
      │
      └─ your project's own Cargo, started once
               │
               ├─ Target folder empty? Before Cargo looks into it, the session
               │  asks for the final result → stored: restore the folder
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

1. **Ask for the final result first.** If nothing was built in the target folder yet, one lookup covers the whole request. A hit restores the folder: programs, libraries and Cargo's own records. In a folder that is kept, nobody asks.
2. **Start Cargo once, always.** It is the project's own, unmodified Cargo with your command. After a hit it finds everything fresh, compiles nothing and starts the tests itself, with its own environment, order and output, so Kiri imitates nothing. After a miss this is the real build, not a planning run.
3. **What Cargo finds fresh costs nothing.** Only commands that Cargo wants to run become requests.
4. **Every request reaches the same session.** A command that uses a library need not look for that library's output again in a target folder that keeps changing. The session also holds what is slow to set up: store connections, digests already made, the identity of the compiler.
5. **Bytes move only where they are needed.** A local command gets a stable file. A remote one gets a digest, so nothing is sent that the service has. What a worker made is downloaded, because the key needs it and Cargo looks for it.

A hit on the whole request has a price and a condition. The price: Cargo calls a unit fresh only if its output files exist, so the libraries are transferred too, although nobody compiles with them. [It is still faster](results.md#the-whole-request-at-once) than restoring command by command. The condition: Cargo judges by file times. The key must cover everything Cargo would check, and restored files carry the time from before the key was made, so that an edit made since then is newer and is compiled.

[The whole request](#the-whole-request) shows how that is done.

Cargo owns resolution, features, profiles and scheduling. Kiri has no scheduler of its own and does not guess what Cargo would do.

Kiri can also be used as `RUSTC_WRAPPER` alone, when something else starts Cargo. The compiles then have the same session. What is missing is what only a parent of Cargo can do: look up the whole request, and wait at the end.

### The session

A session ends with the process it belongs to: the `kiri` command, which starts it beside Cargo, or, without one, the Cargo whose first compile started it. So a killed build leaves none behind, and two Cargos never share one. It first finishes what it has begun: results are stored after Cargo has ended.

Where the session listens is named after its owner, in a folder of the user's in the temporary directory. That is how every later compile finds it. Those that look at the same moment take turns, so only one starts it. If its name is gone, because someone cleaned up temporary files, the next compile starts another, and `kiri` asks both at the end. If no session can start, the compile runs as Cargo's own.

### Why a compiler wrapper alone asks too late

A wrapper sees a command only after the build system has decided to run it. By then every library before it has been restored, whether or not anyone needs it. Sending a whole build to a remote worker as one action asks early, but then one changed file repeats everything. Kiri asks early for the whole result, and after a miss asks again for each command.

The idea of avoiding work through knowledge of the build comes from [Siso](https://chromium.googlesource.com/build/+/refs/heads/main/siso/). Kiri needs no Ninja files, Bazel rules or extra daemon: Cargo remains the source of the commands.

## The whole request

The whole request is one more kind of result in the sequence [below](#a-single-command), `src/worker/kinds/whole.rs`. No command makes it: the session puts it together from the results of the commands. New in the store are only Cargo's records and a list that says which file goes where.

- **Selector:** the arguments, the target folder, Cargo's configuration files, and the variables that choose what is built. **What the build read** (`outside.rs`) is everything outside the target folder that is in the key of any of its commands: sources, manifests and `Cargo.lock`, what build scripts declare, variables, compiler, linker. Each command's tools are looked up with the variables that this command had: `[env]` in Cargo's configuration can name another `CC` than the user's environment. The sources of downloaded packages count too: Cargo doesn't look for changes there, but in an empty folder it compiles what is there.
- **One list for both keys:** the key of a command takes only values whose names were noted when they were read (`noted.rs`). The whole request is looked up by those names. So nothing can be in the key of a command and missing in that of the whole.
- **When it is asked for:** only if the target folder is empty, apart from Cargo's `CACHEDIR.TAG`. So whatever a command reads in it was made by this build and follows from the rest. A folder with a file of your own in it is used as without this step. The `kiri` process sees that by listing one folder.
- **How Cargo waits:** the session begins to look when Cargo starts. In an empty folder Cargo asks the compiler for its version, through Kiri's wrapper, reads the manifests, asks for the version again, and only after that looks into the target folder. rustc answers both questions at once, and Cargo reads an answer to its end. So a small process keeps the second one open until the folder is ready, and Cargo reads the manifests meanwhile. Cargo stores these answers. If Kiri is killed here, the answer ends early but is complete, so nothing wrong is remembered.
- **When it isn't there:** most builds follow an edit, so a miss must be known soon. The key also covers the toolchain and the tools of the system, which a new machine has to read first: that takes as long as to fetch the result. So the list that says what the build read also says which programs those were. The key is made with that and the present sources in a few milliseconds. If there is a result, its files are fetched while the programs are read. Nothing gets its name in the target folder unless they are the same.
- **When it is stored:** only after a build that began that way. While its commands run, the session notes what each one made and read. When Cargo ends, it takes Cargo's records, before a later build can change them. The rest happens in the background, beside the last results of commands. The files that belong to those are not sent twice. The entry is written when all of them are stored.
- **When it is not stored:** if one command has no stored result, if an input changed since before Cargo started, or if another build used the folder meanwhile. What the build began with and what it ended with must be the same, because one key stands for both. The compiler, the linker and the tools must also be the ones that each command got its key with. The Cargo that built must also have the arguments that `kiri` gave it, and the same variables wherever the build read one: a script in between can change them.
- **How it is restored:** first into a folder beside, and from there each part gets its name at once. A restore that is interrupted leaves something that Cargo finds unfinished, and builds. The next build deletes the folder that it worked in. When `kiri` or Cargo ends, for example with Ctrl-C, the restore ends too, and nothing more appears in the target folder.
- **When the store is slow:** a lookup of one command has 3 seconds for each question. If the line is so slow that a question behind the files on their way would take longer, the whole request is given up, and the commands are looked up or run.

Only commands that this Cargo itself started belong to the request. What a build script, a test or the program of `kiri run` builds with another Cargo does not: that one can have other variables, which this key doesn't cover. `cargo run` becomes the program that it runs and keeps its process number, so the session compares what the process was started with too. If such a Cargo builds in the same target folder, the whole is not stored. Doctests are looked up one by one after a hit too, because rustdoc compiles them while the tests run.

The result belongs to its folders, because Cargo's records contain their paths. Another checkout or target folder is a miss, and there the commands are looked up one by one.

After a hit Cargo has the last word. A build script that declares nothing is an example: Cargo records the time of the newest file in the package, so in a new checkout with other file times it wants the script again. Then that one command, and what uses it, comes from the store by itself.

## A single command

Every request goes through one sequence, written once in `src/worker/pipeline.rs`:

```text
selector ─ look up what the last run read ─ key ─ look up the result ─ install ─┐
   │        (not found: the same with what the runs before it read)              │
   │ no answer from the local store, then the shared one                        │
   ▼                                                                            │
 before ─ run ─ collect ─────────────────────────────────── Cargo goes on ◄─────┘
                   │ later
                   ▼
                 reads ─ key ─ unchanged? ─ store the result, then the list that leads to it
```

There are two keys because the inputs are known only after a run. The **selector** covers what is known before: command, tools, working directory and, for a compile, the main source file. It leads to the names of what the last run **read**. The **key** covers the present contents of those names.

One entry under the selector would not be enough. Builds of several branches share a selector, and each run would replace the list that leads to the results of the others. So there is a second entry with up to 32 lists, the newest first. It appears when a run replaces a list with a different one, and holds both. Only a miss with the first list asks for it. The keys from all its lists are then looked up in one round. A hit never changes either entry, because builds that take turns would keep writing.

Each list is an object of its own, so to add one sends no other, and one that is damaged or gone spoils only itself. Two machines that add a list at the same moment can lose one of them. The next run that needs it stores it again. The first entry is as it always was, so older and newer versions of Kiri can use one store.

After an edit in a crate that many use, the crates above it are compiled one after another, and to make each key would only delay the compiler. So the session remembers which libraries it compiled itself. For a crate that uses one, it asks a store for that library's metadata: the local one first, a server together with the list. If the store doesn't have it, nobody has stored a result made with that library, and the compile starts at once. An edit such as a new comment can leave the metadata as it was. Then the store has it, and the lookup goes on. The answer is not remembered, because the library may still be on its way.

Some libraries are never stored, but what uses them is. When a library's result turns out not to be storable, the session forgets that it compiled it, and its users are looked up in full. A user that Cargo starts before that is compiled although a store may have its result.

`collect` takes hold of the outputs before Cargo continues. It keeps the finished files open rather than copying them, and also the libraries that the command read (`held.rs`): the next build can replace them, and a test can delete them, before anyone has looked into them. Of the other inputs it notes the identity: device, inode, length and time. Then, still at once, the key is made, and the identities are compared again. If a source is another one by then, the result is not stored. A library needs no name any more: the held file is asked for its digest, which is usually known since it was compiled. If nobody knows the digest and the name is gone too, the result is not stored, because someone could have written into the file before deleting it. The outputs are read right after the key. After that an edit, another build in the same target or a deleted target changes neither the key nor what is stored under it. An output that is written to in place is not stored.

Some outputs cannot be kept open, so they are copied: `OUT_DIR` is packed into one file, and macOS copies a file that is on another disk than the store. `space.rs` keeps these copies on the store's disk, never in `TMPDIR`. The next session deletes what a killed one left there.

The build comes first. Compressing and writing slow it down even at the lowest priority, so finished results wait in the session's `queue.rs`, and incremental state waits behind them. Whether a result can be stored is decided at once, from its inputs: the next edit or a test may change them. Libraries are read then too, as the next compiles need their digests. One thread does this for each result. Several finish it sooner, but to wake more processors for it makes the compilers slower. A test program is read later, before anything is packed, and only stored if nobody can have written to it since. The queue goes on when nobody compiles: every session of a user holds a lock on one file while it has an open compile, and looks ten times a second whether anyone else does. During a long build its own results wait until the build pauses or ends. For the builds of others a session waits ten seconds after its own last compile. Then it stores two results at a time beside them.

What waits must not fill a disk or use up the open files:

- Copies, and outputs whose files were deleted meanwhile, take space of their own. They are stored at once, beside the build.
- If either would take more than a quarter of the free space, the result is not stored, and Kiri says so once.
- Two results at a time are stored beside the build when all that wait are larger than a quarter of the free space, and eight when they take half of the files that the session may open.

The end of Cargo, also by Ctrl-C or a kill, does not stop the session: it stores what waits. If the session itself is killed, or the machine goes down, everything that still waits is lost. After a long build without a pause that can be nearly all of it. The next build compiles it again.

Two builds can wait with results for the same selector. The list under the selector is then that of the later compile, whichever is stored first. The other one stays in the second entry.

With `CI` set the queue never waits. The machine may be gone after the build, so what is stored beside it need not be waited for at the end. For the same reason `kiri` then also asks sessions of earlier builds to finish, and waits for them. A job that goes on after its builds can wait once, at its end: with `KIRI_SAVE=later` only [`kiri finish`](cache.md#storing-a-result) does this. A session that ends before that leaves a note of what was lost, which the next build or `kiri finish` tells.

Making keys and filling a local store only get the processor and disk time that nobody else wants (on Linux). The exchange with a shared store has normal priority: its time limits must measure the store, not a delay of Kiri's own.

Three steps of an action concern speed only. `prepare` runs just before the command and may fill a folder with what makes it quicker, and then the command runs on this machine. `keep` runs only after a run on this machine, when the result was stored, or could not be although the run is understood, and saves that for others. `renew` runs when a server's result was used instead, and tells the server that what `keep` stored there is still wanted. A compile uses them for rustc's incremental state: `prepare` loads the state made from the most similar sources, and `keep` stores one only if the next compile would gain enough from it ([the rules](cache.md#incremental-builds)). None may change the result: if the command crashes over what `prepare` brought, it runs again without.

**An action** is a command whose result can be stored. `trait Action` lists what is particular to its kind:

| Kind | Stored files | What it read |
|---|---|---|
| `kinds/compile.rs`: library, macro, program | dep-info and what rustc made | dep-info and loaded crates; with macros or assembler includes, the package; when linking, the linker's own list, and where a library of the same name would be found first |
| `kinds/script_run.rs`: running a build script | `OUT_DIR` as one file | its `rerun-if-*` lines, or the package; the variables it asked for (`asked.rs`) |

Cargo starts build scripts itself. After one was compiled or restored, `kinds/launcher.rs` puts a copy of Kiri in its place, so that the start reaches Kiri.

Cargo starts rustdoc itself too, and rustdoc starts the compiler of its own toolchain for each doctest. So `kiri` names a link to itself as `build.rustdoc`, and `kinds/doctest.rs` starts the real rustdoc from a folder that looks like the toolchain but has Kiri as `bin/rustc`. It rewrites the compile of a doctest into the form that `kinds/compile.rs` knows. The session knows which libraries it compiled in this build, and leaves the doctests of those to rustdoc.

**An executor** is a function from a `Request` to a `Run`: the exit status and both streams. `executor.rs` has the local one, which passes the messages on to Cargo as they come. `remote.rs` has the one for workers, whose messages Cargo gets at the end. The key does not depend on which executor ran. One that cannot do the job says so before it has shown or left anything, and the next is tried; the local one is last. Remote workers need only the standard [Remote Execution API](https://github.com/bazelbuild/remote-apis). A result from a worker counts only if the command got the answers there that this machine would have given. `watch` tells what it asked. Its files are then put where a local run would have left them, so all that follows is the same for both: `collect`, the key and the queue.

**A `Request`** holds the program, arguments, directory and environment. **`Services`** holds what outlives a command. Nothing below `worker/mod.rs` looks at the process it runs in, because the session works on requests that came from other processes.

| File | Owns |
|---|---|
| `store.rs` | the local store, which is compressed, and the shared one; the entry format, time limits, going on without a store that does not answer |
| `limit.rs` | the size of Kiri's own local store, and what is deleted first |
| `digest.rs` | the memory of file digests, and `key`, which makes the hash of a key's parts |
| `why.rs` | the last inputs of each command in a folder, only to say why it ran |
| `places.rs` | the folders that differ between checkouts: their symbols in keys, and which results depend on them |
| `state.rs` | rustc's incremental state: choosing the nearest one and filling an empty folder before a compile, storing it after one |
| `pieces.rs` | packing state in pieces of 32 MB, several at a time |
| `events.rs` | the metrics file, and one `kiri:` line per session |
| `queue.rs` | the results that are not stored yet, and whether anyone compiles |
| `space.rs` | the files that Kiri makes itself before it stores them, and the space they may take |
| `services.rs` | putting these together |
| `stage.rs` | the files of one result, on their way to or from a store |
| `held.rs` | finished files that stay readable when their names are deleted or replaced |
| `files.rs` | the files of a package, and noticing when they change |
| `toolchain.rs`, `linker.rs` | the identity of compilers, C tools and linkers; what a link read |
| `rustc.rs`, `depinfo.rs` | reading rustc's arguments and its dep-info |
| `processor.rs` | this machine's processor, for commands that ask for "native" code |
| `remote.rs` | one command on a worker: what it is given, and whether its result counts. `remote/compile.rs` has what a compile needs and `remote/script.rs` what a build script needs, `remote/watch.rs` runs on the worker and lists what the command asks |
| `sent.rs` | which files of this machine a worker gets |
| `asked.rs` | which variables a program asks for |

`native_tool.rs` is a separate, optional helper for C compilers and does not use the pipeline.

## Rules

- **Kiri never changes what a command builds.** It may add only what it needs to observe the command, without changing the result. Optimization levels and incremental compilation are Cargo's to decide.
- **Never slower than Cargo alone.** What Cargo or rustc already has in the target directory is used where it is. Kiri loads something only when that is quicker than making it.
- **A cache problem is not a build problem.** A missing or damaged entry is a miss: build it. A shared store is given up when a call is open and nothing has moved on its connection for 3 seconds. While something is being sent that is 30 seconds, because a busy server can be slow to confirm what it received. A transfer that goes on may take up to ten minutes for each file. Nobody waits a second time for a store that did not answer; the session tries again beside the build and uses the store once it answers. Exit status and messages are the command's own.
- **Ask of every key input which wrong result it prevents.** If two builds can differ in it and still make the same bytes, leave it out.
- **Ask of every setting whether an unknown project needs it.** If only one user's machines do, it goes. Never decide on a crate or package name.

## Adding something

- *A kind:* one file in `kinds/` that implements `Action`, and one line in `kinds::recognise`.
- *An executor:* one file with a function from `Request` to `Run`, tried before the local one.
- *Anything that goes into a key:* pass it through `Places::key`, with sets of paths as maps, and change the version string next to it.

More: [the cache](cache.md), [a shared store](shared-store.md), [remote building](remote-execution.md), [the worker](runner-rollout.md), [when something is built again](troubleshooting.md), [measured results](results.md).
