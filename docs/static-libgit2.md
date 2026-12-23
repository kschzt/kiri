# Prebuild libgit2 for a runner image

Crates that use `git2` depend on `libgit2-sys`, whose build script normally compiles its own copy of libgit2. On a runner with an empty target, that C build runs again. The [recipe](../scripts/libgit2-image/build.sh) builds the same libgit2 source once, as a static library in a prefix you can ship in the runner image. Cargo still runs the `libgit2-sys` build script, which finds the prefix through pkg-config and links it.

This is optional and separate from Kiri's caches. It only helps if your lockfile contains `libgit2-sys` 0.18.8+1.9.7 and your builds often start without a retained target; a warm Cargo target already keeps the compiled library. `libz-sys` is a separate crate and may still compile zlib. We have not published a timing for this change, and the [runner results](results.md#linux-runner-first-build-after-an-app-edit) do not measure it.

**Status:** verified on native x86-64 Linux only. The scripts accept ARM64, but acceptance has not run there. Do not treat an ARM64 prefix as qualified until it has.

**Do not use it if you need Git over HTTPS or SSH.** The library is built without either transport. Enabling the `https` or `ssh` Cargo feature does not add them back, because the build script no longer compiles libgit2. The experimental SHA-256 ABI is off too.

## Build

Use a Debian or Ubuntu builder of the target architecture whose `cc` reports `x86_64-linux-gnu` or `aarch64-linux-gnu`, with Make, CMake, tar, Python 3 and coreutils. Supply `libgit2-sys-0.18.8+1.9.7.crate` from crates.io or an existing Cargo registry cache; the script checks its SHA-256 and downloads nothing.

```sh
./scripts/libgit2-image/build.sh "$CRATE" "$PREFIX"
```

`PREFIX` must be a new absolute path without spaces, in an existing directory. The script does not install anything outside it. The result can be moved, but not to another architecture.

## Accept

Run this against the prefix at its final location in the image:

```sh
RUSTUP_TOOLCHAIN=1.94.0 ./scripts/libgit2-image/accept.sh "$PREFIX"
```

It needs `cc`, `pkg-config`, `readelf` and Cargo, with `libgit2-sys` 0.18.8 and its dependencies already in the offline Cargo cache. Require exit 0. The script links and runs a C program that creates a repository, then builds and runs a fresh Cargo test. It checks the version, that the build script compiled no files, and that nothing depends on `libgit2.so`.

**Use Cargo 1.94 for this check.** The script looks for build-script output where Cargo 1.94 puts it. Cargo 1.100.1, the version this repository pins, uses a different target layout, so the script exits 1 after its Cargo test has passed. That limit is in the check: in a separate x86-64 trial, Cargo 1.100.1 linked the prefix and passed the same version test without compiling libgit2.

The x86-64 acceptance used Ubuntu 24.04, GCC 13.3.0, CMake 3.31.6 and Rust 1.94.0, and passed again after moving the prefix.

## Turn it on

Set these for the builds that should use the prefix:

```sh
export PKG_CONFIG_PATH="$PREFIX/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
export LIBGIT2_STATIC=1
export LIBGIT2_NO_VENDOR=1
```

- `PKG_CONFIG_PATH` locates the prefix.
- `LIBGIT2_STATIC=1` requests static linking for libgit2 alone. Do not set `PKG_CONFIG_ALL_STATIC`; it changes every library found through pkg-config.
- `LIBGIT2_NO_VENDOR=1` makes the build fail if no compatible libgit2 is found, instead of quietly compiling the bundled copy. It also overrides the crate's `vendored` feature.

## Turn it off

Unset `LIBGIT2_NO_VENDOR` and `LIBGIT2_STATIC`, and remove the prefix from `PKG_CONFIG_PATH`. Setting `LIBGIT2_STATIC=0` does not disable it. Removing the path matters too: without it, a build that does not enable `vendored` can still find the prefix. Cargo notices the change, reruns the build script and compiles the bundled source again. You do not need to clean the target.

## Licences

The recipe is MIT, like the rest of Kiri. The library it builds is not. libgit2 is GPLv2 with an exception that permits linking the compiled library into other programs; its bundled dependencies have their own terms. The prefix keeps the licence files and the exact source archive in `share/doc/libgit2-1.9.7/`. Ship that directory with the prefix. If you distribute the prefix or programs linked against it, check which notices you need to include.
