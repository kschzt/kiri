# The cache

Kiri stores what a command produced, so that the same command with the same inputs doesn't have to run again. [How Kiri builds a result](architecture.md) shows where that fits in a build. This page explains what is stored, and when a stored result may be used.

## Finding a result

What a compile reads is known only after it has run once. So there are two lookups:

1. The **selector** is made from what is known beforehand: the command, its tools and the working directory, and for a compile also the contents of the crate's main source file. It leads to a list of the files and variables that the last such run read.
2. The **key** is made from the selector and the *present* contents of everything on that list. It leads to the result.

Change one of those files and the key changes, so the command runs again. An edit that makes it read a different set of files does too. Both keys cover contents, not file times.

Branches of one project often share a selector and still read different files: one of them has a module more, for example. So a store keeps the lists of earlier runs as well, up to 32 for each selector. If the newest list leads to no result, Kiri makes a key from each of the others and asks for all of them at once. It doesn't matter which list leads to a result, because every key covers the present contents of everything on its own list. A lookup that succeeds with the newest list never asks for the others.

## Using a result

Every file is checked against its digest and size while it is read. All of them must be there before any reaches Cargo. If something is missing, damaged or too slow, that is a miss, and the command runs as usual.

Kiri stores programs, never verdicts. A restored test program is run again every time.

## Storing a result

Kiri holds on to the outputs before Cargo continues. It also makes the key at once, and checks that no input changed during the run. Whatever you do next, such as editing a source or deleting the target, does not change what is stored. If something writes into a finished output, that result is not stored. The check itself takes a few milliseconds: if a source is edited or deleted before it is over, that result is not stored. That does not apply to compiled libraries: a test that builds a project and deletes the target directory at once keeps its last compile too. Only packing and writing wait until nothing is compiling. The files are stored first, and then the entries that lead to them. An interrupted upload is simply a miss next time.

This goes on in the background after `kiri` has ended, for some seconds after a large first build. If other builds run meanwhile, it waits for them for ten seconds and then goes on slowly beside them. In CI, where `CI` is set to anything but `false`, Kiri stores beside the build instead, and `kiri` ends only when everything is stored.

Ctrl-C loses nothing that was compiled: it is stored afterwards. But if Kiri's background process is killed as well, or the machine is switched off, everything that still waited is lost. After a long build without a pause that can be nearly all of it, and the next build compiles it again.

If the disk is nearly full, Kiri gives up storing some results to leave space for the build, and says so once. On a disk that only just fits the build this may not be enough, and the build can fail for lack of space.

If your CI job builds first and then tests, it need not wait in between. Set `KIRI_SAVE=later`: Kiri still stores beside the build, but `kiri` ends with Cargo, and the rest is stored while your tests run. End the job with `kiri finish`. It waits for all builds before it on this machine, and tells what was lost:

```sh
export CI=true KIRI_SAVE=later
kiri test --no-run
./run-the-tests
kiri finish
```

Run `kiri finish` also when a test fails, as the same user, with the same `TMPDIR` and in the same container: when that ends, Kiri's background process ends too. Without `kiri finish` nobody tells you what was lost. It succeeds in any case, because a lost result is only compiled again. A build that still runs is not waited for.

A container that ends with its command, and in which `CI=true` is not set, can end before anything is stored. Set it there.

A command that fails stores nothing. A test that fails later doesn't undo the compiles before it: those succeeded.

It doesn't matter where a command ran. A result from a remote worker has the same key as one from your own machine.

## What changed

For each command and folder Kiri remembers the inputs of the last time it ran or was restored: their names, and the beginning of their digests, never their contents or the values of variables. So `kiri build -v` can say what changed when the command runs again:

```
kiri: compiled low: src/lib.rs changed
kiri: compiled app: library low changed
```

[When something is built again](troubleshooting.md#something-was-compiled-that-should-have-been-restored) has the other answers. This is only for the explanation: no lookup and no key uses it. It is in Kiri's cache folder, takes a few megabytes for a project of 500 crates, and is forgotten 30 days after it last changed.

With `CI` set Kiri keeps no such memory, because the machine is usually thrown away. With `-v` it then says that it can't tell why something was compiled.

## Another checkout or build folder

A second checkout, a Git worktree or another target directory can use what the first one stored. That works for most crates from a registry or from Git, and you don't have to set anything.

Some things are made again there, because a restored file must be the one Cargo would have made in this folder:

- **your own crates**, whose results depend on the folder they are compiled in
- **build scripts, and crates that use a macro**: both are programs that are told where the build is, and can do anything with it
- **compiles with an option that Kiri hasn't checked for this**, such as `-C instrument-coverage`

Kiri also searches every output for the target directory, the Cargo home, the toolchain and the folder the compiler ran in. A result that contains one of them is used only where that folder has the same path. Kiri never edits an output or adds a flag to share more. You can do two things for it:

- **Keep the Cargo home at the same path** on machines that share a store. Nearly every library from a registry contains it.
- **[`trim-paths = "all"`](https://doc.rust-lang.org/cargo/reference/profiles.html#trim-paths) in a profile shares more**, with Cargo 1.101 or later. Cargo then replaces these paths itself, so other Cargo homes and more of your own crates can share too. It also replaces them in compiler messages, where an editor may no longer find the file, so that is your choice.

## Incremental builds

For your own crates, Cargo usually asks rustc to compile incrementally: rustc keeps its working state in the target directory and reuses it after an edit. Kiri leaves that folder alone while it has content, so an edit in a warm target directory costs what it costs with Cargo.

On a new machine the folder is empty, and a first edit deep in the project would compile everything above it from nothing. So Kiri also stores the state, as one more output of the compile. When a crate has to be compiled and its folder is empty, Kiri loads state that an earlier build of that crate with the same command and compiler stored, and rustc continues from there. With [remote workers](remote-execution.md) the worker loads it and stores the new one, under the same rules. So a worker can go on from the state of a laptop, and the reverse. What is in the linker doesn't count here, because rustc has finished its state before it links. So after an update of the linker, programs are linked again, but rustc doesn't compile them from nothing.

- **rustc checks an old state** against the present sources and compiles again whatever changed. It misses one thing, also under plain Cargo: a file that inline assembly includes with `.incbin` or `.include`. Kiri doesn't store incremental results of crates that do this, nor their state.
- **State is stored even if the result can't be,** for example because a macro wrote a file during the compile, or a file of the package changed that rustc didn't read. If a source that rustc did read changed meanwhile, neither is stored: the source could have named a file for the assembler. Files in `OUT_DIR` don't count here, because a macro writes them before rustc reads them.
- **Kiri loads the nearest state, not the latest.** State saves most when it comes from similar sources: after one new type that derives a common trait, rustc checks most of the crate again, and the state of another branch can contain many such types. So a store keeps up to sixteen states of each command, with the digests of the sources each was made from: those of the crate, and of your own libraries that it uses, since a new type in one of them has the same effect. Kiri takes the one with the fewest changed files, and the newest if two are equal. Kiri notes where the sources of each library are, beside the state in the target folder. Where plain Cargo compiled a library, the note is missing, and no state is stored for the crates above it.
- **State is stored only if the others are not nearly as good.** State is large, so Kiri stores it in two cases. At least half the square root of these files changed since the nearest one, for example 5 of 100. Or the compile took more than a third of what it takes without state: a change of one type that is used everywhere can cost that much, and the next compile from the old state would pay for it again. Time in which the compiler stood still, because the machine was busy, doesn't count. Some crates take that long after every edit, so on a machine that compiled the crate before, it must also have taken one and a half times as long as the quickest compile there. If there are sixteen already, it takes the place of the oldest. With up to four files, any change counts. State of a crate that compiles in a moment isn't stored. It is loaded only when that is quicker than compiling without it. Kiri's own store gives up state before the latest results.
- **A build that waits for its uploads leaves out state that isn't worth fetching back.** That is so with `CI` set, unless `KIRI_SAVE=later`. Kiri then compares as it does for a load: if this machine's line would need more than half of the time that the crate takes without state, the state isn't stored on the server. That goes by the speed at which results came, as it is about fetching back and not about sending. The crate's result is always stored, and so is state that replaces one over which rustc crashed. As long as the speed of the line isn't known, all state is stored. The catch: a machine with a faster line to the same store doesn't find that state either, and goes on from an older one or none. With `KIRI_SAVE=later` nobody waits, and all state is stored.
- **Events show how near the state was.** `state_loaded` has `changed_files` and `files`: how many sources differ from those of the loaded state, and how many it was made from. `state_stored` and `state_not_stored` have the same for the nearest state in the store.
- **State stays as long as the result is used.** A shared server that is full usually deletes whatever hasn't been used for the longest time. So when a build uses a crate's result from it, Kiri also asks the server for that crate's state, which counts as a use. No compile waits for this. The `session` event says for how many commands it asked (`states_asked`) and how many of them have complete state (`states_whole`). If you run NativeLink: its `existence_cache` answers such questions itself, without the store below it noticing a use, so state can still go first behind one. [Operating a shared store](shared-store.md) says how much room it needs.
- **With `CI` set, newer Cargo turns incremental compilation off,** and then there is no state to store or load. We saw it with 1.100.1; 1.94.0 did not do it. If your CI machines should use state for your own crates, put `incremental = true` under `[build]` in `.cargo/config.toml`, or set `CARGO_INCREMENTAL=1`. Both also apply to release builds: set `CARGO_INCREMENTAL=0` for those.
- **Incremental results have their own keys.** rustc divides the code differently when it compiles incrementally, so optimized programs can run a little slower. A build that didn't ask for that doesn't get such a result.

In a large crate, rustc may reuse little of its state. [Large crates](large-crates.md) says why, and what to change.

## Local and shared stores

The local store is asked first, then the shared one. What comes from the shared store is kept locally as well. In CI, where `CI` is set, a shared store is used alone, because a machine that starts empty gains nothing from a second copy.

If the server offers zstd in its capabilities, objects over 512 KiB travel to and from the shared store compressed. On NativeLink, `remote_cache_compression: true` in the instance's `capabilities` turns this on. It saves about three quarters of the traffic for programs and debug info, and costs the server processor time on every read. That pays on slow or metered connections; on a fast network, a large file can take longer.

Local files are compressed with zstd, which takes about a quarter of the space for test programs. Kiri's own store holds 10 GB: when a session ends and it is larger, Kiri brings it down to 9 GB. Older versions of the same result go first, then what hasn't been used for longest. If a file is gone, that is an ordinary miss. If its contents are damaged, Kiri deletes it, compiles and stores a good copy. A folder that you name with `KIRI_LOCAL_STORE` is yours: it is used in CI too, and Kiri deletes nothing from it but damaged files.

A shared store is any service that speaks the [Remote Execution API](https://github.com/bazelbuild/remote-apis): its action cache holds the entries, its content-addressable store the files. The entries are Kiri's own, so other clients of the same service don't share results with Kiri. They aren't commands for a worker either.

**Everyone who can write to a store can decide what others run.** A digest proves that a file is the one the entry names, not that the entry is honest. Share a store among people and machines that trust each other, as you would a package registry, and control access where the store runs. Kiri itself has no roles or permissions.

Stored files contain what the build put into them, including values read with `env!` or printed by build scripts. Give secrets to programs when they run, not when they are built.

## What the key can't see

A build script or macro can read something without telling Cargo or the compiler: a file elsewhere, the clock, the network. Cargo has the same blind spot in a warm target directory, but an empty one runs everything again, and a restored result doesn't. Declare such inputs with `rerun-if-changed` or `rerun-if-env-changed`. The [worker guide](runner-rollout.md) lists the known cases.
