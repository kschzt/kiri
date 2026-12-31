# Why Kiri, next to Cargo, sccache and Bazel?

A new CI machine has to run one test. Another machine built the same test program an hour ago. The program is still stored, but the libraries it was linked from are gone.

Should the test wait until those libraries are built again? No. The linker needed them; the test doesn't. Kiri is built around that difference, for ordinary Cargo projects.

## When you ask decides what you save

A test program `app` uses the libraries `left` and `right`.

- **A compiler wrapper** is asked once for each compiler command. By the time Cargo asks for `app`, it has already asked for `left` and `right`, so both were restored or built.
- **A saved target folder** is asked once. After an edit it is out of date, and you download all of it, needed or not.
- **Kiri** remembers what the last build of the same request used. With a new target folder it fetches all of that while Cargo starts, so `left`, `right` and `app` are here when Cargo asks for them. After an edit in `left`, `right` is restored, and `left` and `app` are built.

## What the others do well

| Tool | Use it when | What Kiri adds |
|---|---|---|
| [Cargo](https://doc.rust-lang.org/cargo/) alone | You keep your target folder and edit on one machine. That is fast already. | Reuse after `cargo clean`, in a new checkout at the same path, on another machine, and after switching branches |
| [sccache](https://github.com/mozilla/sccache) | You want a well-tested cache for compiler commands, also for C and C++. | Fetching what the last build used before Cargo asks. Linked programs and whole build script runs, which sccache [doesn't store](https://github.com/mozilla/sccache/blob/main/docs/Rust.md); proc macros without a setting |
| [Bazel](https://bazel.build/), [Buck2](https://buck2.build/) | One build covers many languages, and you can maintain build rules for it. | Remote builds and shared results with only `Cargo.toml` and `Cargo.lock` |
| [NativeLink](https://github.com/TraceMachina/nativelink), [Buildbarn](https://github.com/buildbarn) | You need a shared store or remote workers. | Kiri is a client for these. It works with any standard REAPI service and needs none for local use. |

Bazel knows every input because you declare it. Kiri has to find out what a command read, from the compiler, the linker and the build script. Where that isn't possible, the command runs as usual. That is the price of not writing build rules.

The idea of avoiding work through knowledge of the build comes from Chromium's [Siso](https://chromium.googlesource.com/build/+/refs/heads/main/siso/), which does it for Ninja.

## When Kiri doesn't help

- You keep your target folder and change one crate. Cargo already does the minimum.
- Every build changes something that all crates depend on.
- The time goes into running tests, not into building them.
- The network is slower than the compiler.

[How Kiri builds a result](architecture.md) explains the design. The [results](results.md) include the cases where Kiri is slower.
