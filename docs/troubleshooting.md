# When something is built again, or slow

Kiri says little during a build. This page shows how to find out what it did, what the reasons mean, and what to do about them.

## See what happened

Name a file, with its full path, and build:

```sh
rm -r target
KIRI_NATIVE_METRICS=/tmp/kiri.jsonl kiri build
```

Each line of the file is one event as JSON. New lines are added at the end, so delete the file before the next try. `phase` says what happened. Events about a compile begin with `library_`, for programs and tests too, and have `crate`, `input` (the main source file) and `role`. Those about a build script run begin with `script_` and have `package`.

| Event | Meaning |
|---|---|
| `library_hit`, `script_hit` | Restored. `tier` says from where, `ms` how long it took. With `other_list` it was found through the [list of an earlier run](cache.md#finding-a-result). |
| `library_miss`, `script_miss` | The store in `tier` has no result for these inputs, or a file of the result is gone. |
| `library_skipped` | It ran because waiting for the store in `tier` would have [taken longer](architecture.md#the-hint): the line to it is slow. `run_ms` is what the command took when it last ran. With `left_bytes` the store has the result, so no input needs looking for. Without, it had not answered yet whether it has it. `left_bytes` is what the line still had to bring for it, with what it would have brought for others in the same time, and `rest_ms` how long that would have taken. |
| `library_published`, `script_published` | It ran and was stored, unless the store had the same already. `run_ms` is the run itself, `turn_ms` how long it waited for its [turn](remote-execution.md#how-many-at-once) before that, if it did, `own_ms` what Kiri took before it, `key_ms` and `upload_ms` what it took after it, while Cargo went on. `bound` names the folders the result [depends on](cache.md#another-checkout-or-build-folder), and `why` says [why it ran](#something-was-compiled-that-should-have-been-restored). |
| `library_local`, `script_local` | The result was not stored, or this command never is. `reason` says why. |
| `library_store_error` | A store failed. `reason` says how. The command ran as usual. |
| `library_remote` | It ran on a [worker](remote-execution.md). `remote_ms` is all that took, and [its parts](measuring.md#where-the-time-of-a-remote-compile-goes) are beside it. `inputs` and `input_bytes` are what it needed, `output_bytes` what the service stored of it, `rounds` how often it ran there. `state` has the [compiler state](cache.md#incremental-builds) that it began with, if there was one. |
| `library_remote_declined` | It was meant for a worker and ran on your machine. `reason` says why. The parts tell what the attempt took. |
| `library_crash` | The compiler crashed over a stored compiler state. It ran again without. |
| `state_loaded`, `state_not_loaded` | A crate had to be compiled, and Kiri knew of no state for it in the target folder: whether a store had [compiler state](cache.md#incremental-builds). |
| `state_stored`, `state_not_stored` | Whether its new state was stored, with `remote` if a worker made it. |
| `session` | One line at the end: `served` commands, of which `restored`. `early_bytes` is what the [hint](architecture.md#the-hint) had fetched, and `early_unused` the part of it that no command asked for. |

To list the reasons, the most frequent first:

```sh
jq -r 'select(.reason) | "\(.phase): \(.reason)"' /tmp/kiri.jsonl | sort | uniq -c | sort -rn
```

## Something was compiled that should have been restored

Build with `-v`. At the end Kiri then names [what changed](cache.md#what-changed) for each command that ran:

```
kiri: compiled low: src/lib.rs changed
kiri: compiled mid: library low changed
kiri: compiled app (test): library low and 1 more changed
```

A result that was [not stored](#reasons-a-result-was-not-stored) has that reason instead. With `CI` set Kiri doesn't remember inputs, and one line says so.

The events have the same. A miss doesn't say which input differs, but `library_published` and `script_published` do. They compare with the last time that the same command ran or was restored in this folder. `why` is one of these:

| `why` | Meaning |
|---|---|
| `changed` | `changed` names up to ten inputs that differ, and `changes` says how many do: a path within the package, `library NAME`, `variable NAME`, or for a build script the path of a tool or of the system's list of packages. |
| `new command` | Kiri [remembers](cache.md#what-changed) no such command in this folder. Other flags, features, profiles or compilers make another command. |
| `result gone` | Nothing changed, and no store had the result. |
| `not known` | Something changed that has no name here. |
| `not kept` | `CI` is set. There Kiri doesn't remember inputs. |

If that is not enough:

- **On one machine, with the target folder kept,** ask Cargo: `cargo build -v` prints why a crate is `Dirty`.
- **Between two machines,** compare the events of the same crate. If `argv_cwd_digest` differs, the command itself or its folder does: flags, features, profile, compiler path, or the place of the project. If it is the same, look at the contents: a source, a dependency that was itself compiled again, a variable the source reads, or another compiler or linker.
- **Look at the first miss, not the longest list.** One crate that is compiled again can change everything above it.

Usual causes:

| What you see | Cause | What to do |
|---|---|---|
| Nothing is restored on another machine | The Cargo home is at another path, or the compiler or linker differs | Use the same path and the same image |
| Only your own crates are compiled | The project or its target folder is at another path. Your own crates [belong to their folder](cache.md#another-checkout-or-build-folder) | Build at the same path |
| Developers don't get what CI built | With `CI` set, newer Cargo compiles your own crates without incremental state. That is another command with another result. Dependencies are shared | Expected |
| All build scripts run again, and `-v` or the events name `/var/lib/dpkg/status` or another list of packages | A package was installed or upgraded, perhaps by the system itself: a new image, or automatic updates. A script can use any header or library that is installed, so its key holds the whole list, and machines with different lists don't share these results | Expected once per change. What the scripts write is mostly the same, and then nothing is compiled again |
| No events at all | `KIRI=off` is set, the path of the file is relative, or another compiler wrapper doesn't hand on to Kiri | See the [worker guide](runner-rollout.md) |

## Reasons a result was not stored

These come with `library_local` and `script_local`. The build is not affected; the next one just can't reuse this result. It may still find the [compiler state](cache.md#incremental-builds).

| Reason | Meaning | What to do |
|---|---|---|
| `source changed during compilation: FILE` | The file was written, or its attributes changed, after the compiler started. Nobody can tell which version it read. | After an edit during the build: nothing. If it happens every time, find what writes the file. A file time in the future has the same effect. |
| `package changed during compilation: FILE` | The same for a file that a macro could have read, or one that came or went. | Let tests and scripts write to `OUT_DIR` or the target folder, not into the package. |
| `dependency changed during compilation: FILE` | A library was replaced meanwhile. | Don't let two different builds write to one target folder. |
| `an input changed` | The main source file or a tool changed before the key was made. | Nothing. |
| `gone before it was read: FILE`, `a later build replaced the outputs`, and others with `replaced`, `written` or `touched` | Something deleted or wrote into a finished file before Kiri had looked at it. | Nothing, unless it happens every time. |
| `not enough free disk space` | Waiting results would have taken more than a quarter of the free space. | Free some space. |
| `argument …` | An option that Kiri doesn't know, or a program linked for another `--target`. It always runs. | If it is a common option, [report it](../CONTRIBUTING.md). |
| `a workspace wrapper` | Another tool than Clippy stands between Cargo and rustc. | Kiri can't see what it reads. |
| `a Clippy lint reads other manifests` | A lint of the group `clippy::cargo` is on. | Run that group in a separate job. |
| `an incremental compile with assembler includes` | rustc doesn't notice when an included assembly file changes. | Compile that crate without incremental state. |
| `the linker cannot list its inputs`, `the linker is started without a driver`, `the build asks for its own linker dependency file` | Kiri can't find out what the link read. | Use a current GNU ld or LLD through the C compiler, as Rust does by default. |
| `declared file is missing: FILE` | A build script names a file in `rerun-if-changed` that doesn't exist. Cargo runs such a script every time, and so does Kiri. | Correct the name, if it is a mistake. |
| `OUT_DIR was not empty` | The script ran before in this target folder. | Nothing. |
| `it names its own file outside OUT_DIR: FILE` | The script told Cargo about a file that Kiri wouldn't restore. | Write it to `OUT_DIR`. |
| `written during the run: FILE`, `a file of the package went away` | The script changed its own package. | Write to `OUT_DIR`. |

## Reasons why a compile stayed here

With `KIRI_REMOTE=on`, `library_remote_declined` has one of these. The compile then ran on your machine, and its result is stored as usual.

| Reason | Meaning |
|---|---|
| `rustc has state from an earlier compile here` | With that state your machine is quicker. |
| `it lacked files in N runs: …` | The worker missed other files each time, until ten attempts were over or your machine would have been quicker. Kiri remembers the files, so the next build sends them at once. Usual with a new toolchain. |
| `not tried again yet: …` | No worker could run it the last time, for the reason that follows. Kiri [tries again](runner-rollout.md#remote-workers) when that costs little beside the compile itself. |
| `it reads a variable that stays here: NAME`, `nobody hears which variables PROGRAM reads: NAME`, `it asks about the machine: PATH`, `it writes to PATH, which would stay there` | A macro did something for which a worker could give another result. |
| `it makes the system call N: PROGRAM` | The same: the answer could be another one on a worker. |
| `it may hold a credential: FILE` | A macro opened a file that only you can read, or Cargo's credentials or [settings with a secret](runner-rollout.md#remote-workers). |
| `the linker is a script, which may read any variable` | A worker gets only some of your variables. [Name the real linker](remote-execution.md#what-happens), and it links there. |
| `asks for this machine's processor` | The command compiles for the `native` processor. |
| `it failed there: …` | An error counts only when the compiler on your machine reports it too. |
| `the worker has no namespaces: …`, `the worker cannot run it: …` | The workers lack [something they need](runner-rollout.md#remote-workers). |
| `it takes longer than N s` | All attempts on a worker together took longer than `KIRI_REMOTE_TIMEOUT`. |
| `every worker was busy for 60 s` | Others got a worker meanwhile and this one did not, so it ran here. The next ones still go to the service. If it comes often, the service needs more workers. |
| `no answer: the service has no workers` | Nothing of this build ran on a worker for a minute while this one waited, or for two if others had stopped waiting before. With `KIRI_REMOTE_PLATFORM`, no worker may have those properties. The rest of the build runs on your machine until the service answers again. |
| `no answer: the workers cannot start programs of this machine (x86_64): …` | They have another processor, or something else keeps Kiri from starting there. The same follows. [Choose others](remote-execution.md), if the service has them. |
| `no answer: KIRI_REMOTE_PLATFORM needs name=value, …` | Correct the setting. The same follows. |
| `the service refuses: …`, `remote execution error …` | The service did not accept the command, and says why. If it has not run anything of this build yet, the reason begins with `no answer`, and the same follows: it may refuse properties that it does not know, or a `KIRI_REMOTE_TIMEOUT` that is too long. |
| `no answer: …` | The service stopped answering. The same follows. |

## Reasons about compiler state

State only saves time. Without it, a crate is compiled as Cargo would compile it in an empty target folder.

`state_not_loaded`:

| Reason | Meaning |
|---|---|
| `no store has it` | Nobody compiled this crate with this command and compiler at this path, or the server has dropped its state. If it comes often on a shared store, the store is [too small](shared-store.md#when-it-is-full). |
| `already in the target` | No store has it, but the target folder already had state for this command, for example from plain Cargo. Nothing is missing. |
| `part of it is gone` | The server dropped some of its files. The same advice. |
| `the store takes long to answer`, `loading would take … s, and a compile without state … s` | Loading would not have paid. The connection is slow or busy. |
| `a store does not answer` | See [below](#kiri-prints-a-line). |

Crates that compile in under half a second have no such event: their state is never stored.

`state_not_stored`:

| Reason | Meaning |
|---|---|
| `a stored state is nearly as good` | Few files changed since, and it saved most of the compile. The usual case after a small edit. |
| `compiling without state is about as quick` | The crate is small. |
| `loading would take … s, and a compile without state … s` | The build waits for its uploads, and this machine would not load the state again over its line. [`KIRI_SAVE=later`](cache.md#incremental-builds) stores it. |
| `the sources of LIBRARY are not known` | Plain Cargo or an older Kiri filled this target folder, or it was copied here from another path. Kiri can't tell how near the state would be to others, so it stores none. The crate's result is stored as usual. An empty target folder ends it. |
| `rustc's lock was not seen` | The compile was over in a moment. |
| `a later compile started` | You were quicker than Kiri. The next compile stores its own. |
| `no store answers` | See below. |

In `state_loaded`, `changed_files` of `files` says how near the state was. If many files differ and the compile still takes long, that is why. If few differ and it takes long all the same, see [large crates](large-crates.md).

## Kiri prints a line

Kiri prints at most one such line for each build about its stores and workers, with the first reason. The build goes on. With `-v` there are also those that say [why something was compiled](#something-was-compiled-that-should-have-been-restored).

- **`shared store problem, compiling instead: …`** The server didn't answer in time, refused, or sent something damaged. Kiri goes on without it and asks it again in the background. Check the address, `KIRI_STORE_INSTANCE`, and that the server runs.
- **`KIRI_STORE_URL is not used: …`** No store can have that address, so nobody is asked. The local store works as usual. In CI there is none unless you name one.
- **`building here and not on remote workers: …`** Nothing runs on the workers for now, and the line says why: `the service has no workers`, or [another reason](#reasons-why-a-compile-stayed-here). Kiri asks again in the background, and uses them as soon as they answer.
- **`some results were not stored: not enough free disk space`** See above. It may appear in the next build.
- **`this build ran without the cache: …`** Kiri's [session](architecture.md) could not start, for example because a folder can't be written, or it ended early. What was compiled without it is as with plain Cargo.
- **`the session ended before everything was saved`** Only with `CI` set, or from `kiri finish`. Later builds compile what is missing.
- **`saving 12 results to the store`** Only with `CI` set: the build is over and Kiri waits for its uploads. With `KIRI_SAVE=later` it doesn't, and [`kiri finish`](cache.md#storing-a-result) does.
- **`2 results were not stored: …`** Only with `CI` set, or from `kiri finish`: the store did not take them, for the reason given for the first. Later builds compile them again.
- **`a build still runs, and its results are not waited for`** From `kiri finish`. Run it after the builds of the job.
- **`this build has a compiler wrapper of its own (…)`** Cargo has room for one wrapper, and yours stays. Kiri caches what it hands on.

To rule Kiri out, run the same command with `KIRI=off`. If a build differs from plain Cargo's, please [report it](../CONTRIBUTING.md).

## The same library is compiled twice

`cargo test -p x` after `cargo test --workspace` often compiles libraries again that haven't changed. That is Cargo, not the cache: it chooses the features of a dependency from the packages you select.

Suppose `x` needs `util` with feature `a`, and `y` needs it with feature `b`. For the workspace Cargo compiles `util` with both. For `-p x` it compiles it with `a`, for `-p y` with `b`. Those are three different libraries with three different keys, and so is everything above them. Each one is stored and restored on its own, but the first time each one has to be compiled.

Cargo has a setting for this, `resolver.feature-unification`, which is [not stable yet](https://github.com/rust-lang/cargo/issues/14774). Until it is, a small crate does the same for tests. It has no code; it names the shared packages with all the features the workspace uses:

```toml
# features/Cargo.toml, with an empty src/lib.rs
[package]
name = "features"
version = "0.0.0"
edition = "2024"

[dependencies]
util = { path = "../util", features = ["a", "b"] }
```

```toml
# in each crate of the workspace
[dev-dependencies]
features = { path = "../features" }
```

Now `cargo test --workspace`, `cargo test -p x` and `cargo test -p y` use one `util`. We checked this with Cargo 1.94: one library instead of three. It does nothing for `cargo build -p x`, because Cargo leaves out dev-dependencies there. The price is that every test build also compiles what the crate names, even if `x` doesn't need it.
