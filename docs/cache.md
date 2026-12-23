# The cache

Kiri stores what a command produced, so that the same command with the same inputs doesn't have to run again. [How Kiri builds a result](architecture.md) shows where that fits in a build. This page explains what is stored, and when a stored result may be used.

## Finding a result

What a compile reads is known only after it has run once. So there are two lookups:

1. The **selector** is made from what is known beforehand: the command, its tools and the working directory. It leads to a list of the files and variables that the last such run read.
2. The **key** is made from the selector and the *present* contents of everything on that list. It leads to the result.

Change one of those files and the key changes, so the command runs again. An edit that makes it read a different set of files does too. Both keys cover contents, not file times.

## Using a result

Every file is checked against its digest and size while it is read. All of them must be there before any reaches Cargo. If something is missing, damaged or too slow, that is a miss, and the command runs as usual.

Kiri stores programs, never verdicts. A restored test program is run again every time.

## Storing a result

The outputs are set aside before Cargo continues, so later steps can't change what gets stored. Then, in the background, Kiri checks that no input changed during the run, uploads the files, and only then writes the entries that lead to them. An interrupted upload is simply a miss next time.

A command that fails stores nothing. A test that fails later doesn't undo the compiles before it: those succeeded.

It doesn't matter where a command ran. A result from a remote worker has the same key as one from your own machine.

## Local and shared stores

The local store is asked first, then the shared one. What comes from the shared store is kept locally as well.

A shared store is any service that speaks the [Remote Execution API](https://github.com/bazelbuild/remote-apis): its action cache holds the entries, its content-addressable store the files. The entries are Kiri's own, so other clients of the same service don't share results with Kiri. They aren't commands for a worker either.

**Everyone who can write to a store can decide what others run.** A digest proves that a file is the one the entry names, not that the entry is honest. Share a store among people and machines that trust each other, as you would a package registry, and control access where the store runs. Kiri itself has no roles or permissions.

Stored files contain what the build put into them, including values read with `env!` or printed by build scripts. Give secrets to programs when they run, not when they are built.

## What the key can't see

A build script or macro can read something without telling Cargo or the compiler: a file elsewhere, the clock, the network. Cargo has the same blind spot in a warm target directory, but an empty one runs everything again, and a restored result doesn't. Declare such inputs with `rerun-if-changed` or `rerun-if-env-changed`. The [worker guide](runner-rollout.md) lists the known cases.
