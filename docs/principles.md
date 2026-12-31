# Engineering principles

These are the rules we design and review by. [How Kiri builds a result](architecture.md) describes the design.

## The result is the same as Cargo's

A miss costs time. A wrong hit gives you the wrong program. So a result is reused only when everything it depends on is the same: the command, the tools, and what the last run read. If Kiri can't tell what a command read, it runs the command and stores nothing.

Files that are *not* there count too. A new `mod.rs` beside `x.rs` turns a build into an error, and a new library in an earlier search directory changes what the linker picks. A key that covers only the files read last time misses both.

Every new kind of reuse comes with two tests: one that hits, and one with a changed input that must miss. Compare both with plain Cargo in an empty target folder.

## Tests always run

Compiled programs are reused. Test results never are. A test can depend on the time, the network or a file nobody declared. A good check is an edit that must make a test fail: a stale program would still pass it.

## Cargo stays in charge

You don't write a second set of build rules. Cargo chooses versions, features, profiles and order, and your project's own Cargo runs the tests. Kiri answers Cargo's requests; it doesn't predict them. No decision depends on the name of a crate.

## Avoid work first, then place it

Fetch what the last build used before anyone asks for it, and let each command decide by its own key. So one edit doesn't rebuild everything, and an old hint can't give a wrong result. What Cargo finds fresh in your target folder costs nothing.

What is left runs where it finishes soonest. Many busy workers are not a goal; a short wait for you is.

## One way to work

One build session, one kind of key, one path from lookup to storage. A result built on a worker is stored under the same key as one built on your machine, so either can use the other's. An idea that needs its own mode has to fit into this path or stay out.

The local store works without a server or an account. A shared store or workers need only the address of a standard [REAPI](https://github.com/bazelbuild/remote-apis) service. Code for one provider doesn't belong in Kiri.

## A broken store is only a slow build

Entries disappear, disks fill up, connections drop, and two jobs write the same result. None of these may fail a build that plain Cargo would finish. Check the contents of a file before using it, write the entry that leads to a result last, and when in doubt compile.

A checksum shows that a file is what was stored, not that whoever stored it was honest. Let only machines you trust reach a shared store.

## Say what happened

Show the compiler's messages and the test results first. When someone asks why a crate was built again, answer in Cargo's terms and name the input that changed. If Kiri doesn't know, it says so.

## Measure what someone waits for

A speed claim is the time from the command to the same verdict, measured [as described here](measuring.md). Losses are published next to wins.
