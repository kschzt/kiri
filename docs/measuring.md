# How to measure Kiri

Measure the time until the same useful result. A lookup, a restored program and a finished test run are three different finish lines. For tests, stop the clock when the last one has reported. The [results](results.md) follow these rules.

## Choose the starting point

Most wrong comparisons come from two sides that start differently. Write down what each side has:

| Situation | Target folder | Store | Compare with |
|---|---|---|---|
| Edit on your own machine | kept | filled | Cargo with the same kept folder |
| New machine, same source | empty | filled from the same source | Cargo with an empty folder |
| New machine after an edit | empty | filled from the source before the edit | Cargo with an empty folder |
| First build ever | empty | empty | Cargo with an empty folder |

The third row matters most for CI. The second is the easiest to win and says little about the third. In the first, plain Cargo is hard to beat.

## Keep everything else equal

- Build Kiri with `--release --locked`. A debug build of Kiri spends its time on hashing.
- Use the same source, `Cargo.lock`, toolchain, profile, features, command and paths.
- Let Kiri know the toolchain, or say that it did not. It reads the compiler and its libraries once and remembers them in its cache folder, for all projects. The first compiles with a new toolchain, or with an empty cache folder, wait for that: 0.2 s with 320 MB of toolchain in memory, longer from a slow disk. `kiri` starts to read as soon as Cargo asks for the version of the compiler, so part of that time passes while Cargo gets ready.
- Use the same environment variables. `CI` alone matters: Cargo 1.100.1 compiles your own crates without incremental state when it is set, while 1.94.0 ignores it.
- Give both sides the same CPUs and memory. `-j 8` on a machine with 32 CPUs is not a machine with 8.
- Count remote workers as computers. Say how many there were and what the client did itself.
- Make a real edit in a real checkout. File times from an unpacked archive can make an edit look older than the last build.
- Fill a separate store for each trial, and keep the file system cache in the same state for both sides.

## Run it

1. Time the whole command from outside, from start to exit. Kiri's own timers don't include its start or its last uploads.
2. Run each side at least five times and change the order between rounds.
3. Compare within a round, then take the median of those ratios. Give the range too. One run shows the size of an effect, not a speedup.
4. Report the cost of filling the store separately: the time it added, the uploads that went on after it, and the size.
5. Keep failed and slow runs. A run that stopped at its first failing test is not a fast run.

## Check that it was the same work

- Both sides ran the same tests, by name, with the same results.
- An edit that must break a test breaks it on both sides.
- Count compiler starts from outside, for example with a small script as `RUSTC` that writes a line and then starts the real one. A short time alone doesn't prove a hit.
- With another build system, compare what was built. Bazel may also run lints or build its own C toolchain, so the difference in time is not only about the tool.

## Find where the time goes

Durations of steps that overlap can't be added up. `cargo build --timings` shows whether a crate waited for a dependency, for a free job, or for its own compiler. Look at the longest chain of steps that wait for each other: neither more workers nor a faster lookup makes a build shorter than that.

For each step, compare the time to restore it with the time to run it. A script that takes a few milliseconds can cost more to restore than to run.

## Where the time of a remote compile goes

The events `library_remote` and `library_remote_declined` in the [metrics file](troubleshooting.md) have these parts, in milliseconds, all rounds together. A part that the service does not report is missing.

| Part | What it is |
|---|---|
| `find_ms` | finding the inputs and making the action |
| `ask_ms`, `send_ms` | asking what the service lacks, and sending that |
| `wait_ms` | waiting for a worker |
| `inputs_ms` | the worker puts the inputs in place |
| `run_ms` | everything that runs there. `command_ms` of it is the compiler itself |
| `outputs_ms` | the worker stores the outputs |
| `other_ms` | the rest of the time until the answer was here |
| `fetch_ms` | fetching the results |

`jq -s 'map(select(.phase=="library_remote")|.outputs_ms)|add' FILE` adds one part up over a build. Parts of different compiles overlap, so a sum shows how much work there was and not what the build waited for. For that, look only at the compiles in the longest chain of `cargo build --timings`.

## Try public projects

`scripts/check-projects.py WORKER scripts/check-projects.toml WORKDIR` builds the pinned public projects in that list with plain Cargo and with Kiri. It prints what was restored, why anything was not, and any file, message or test verdict that differs.
