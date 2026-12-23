# Build a local Linux ARM64 SDK

Kiri ships an assembly recipe, not an image or a download service. `linux-aarch64-gnu-rust-v1` is implemented in Rust. It accepts two already verified, expanded input trees, not a Dockerfile, shell program, package-manager transaction or archive. Assembly never launches input binaries, runs hooks, contacts a cache or acquires privileges. Use a trusted working directory outside the source material. The SDK commands bypass runner policy and credentials.

## Prepare the ingredients

Use an unprivileged Linux ARM64 account and private, canonical absolute directories. Keep inputs immutable for the whole operation, with no overlapping mounts, concurrent writers, credentials, project checkout, package caches or machine-specific state. Use an ordinary local filesystem supporting Unix modes, symlinks, fixed mtimes and Linux no-replace rename. Allow space for a full copy per output. Current limit: 32 GiB and 300,000 entries combined.

* `INPUTS/linux/` is a curated ARM64 GNU userspace, **not the host `/`**. Include glibc, headers, CRT objects, compiler and linker support files, shell and basic utilities. `bin/sh`, `bin/bash` (for the compiler wrapper), `usr/bin/{cc,ld,ar,env,date,mktemp}` and `lib/ld-linux-aarch64.so.1` must resolve to ARM64 ELF executables. Use relative internal links; absolute, escaping and broken links, setuid/setgid files and special devices are refused. Leave `/dev`, `/proc`, `/tmp`, `/src`, `/target`, `/pilot` absent or empty. `/opt/rust`, `/opt/vendor` and `/opt/kiri-git` must be absent.
* `INPUTS/rust/` is a relocatable toolchain prefix, e.g. the contents of a verified `1.94.0-aarch64-unknown-linux-gnu` installation, not rustup proxy links. Include `bin/{rustc,cargo,rustdoc}`, compiler libraries, codegen backends and `lib/rustlib/aarch64-unknown-linux-gnu/lib/libstd-*.rlib`. Kiri places the prefix at `/opt/rust`.

Verify upstream signed distribution metadata and package/archive hashes **before** preparing the directories. Retain the origin, version, architecture, approved hashes, trust keys, preparation steps and redistribution terms separately. Do not copy secret material. Acquisition, extraction, distro-specific setup and verification of upstream signatures are outside this first recipe. The layout check inspects headers, not dynamic linking or compiler behavior.

## Review and pin once

```sh
umask 077
cargo kiri sdk doctor
cargo kiri sdk doctor "$INPUTS"
cargo kiri sdk lock "$INPUTS" > "$REVIEW/sdk.lock.json"
sha256sum "$REVIEW/sdk.lock.json"
```

The first doctor checks the host; the second scans both input trees. Bubblewrap presence is informational, not sandbox qualification. The proposed lock contains only `recipe`, `linux`, `rust` and `root`. Review the component digests against independently prepared ingredients and distribute the approved lock SHA-256 separately. A digest computed from the same untrusted download is not an approval. Do not regenerate the lock automatically on mismatch. The pin covers the exact lock bytes including the trailing newline.

## Rebuild and verify

```sh
set -eu
umask 077
cargo kiri sdk build "$LOCK" "$APPROVED_SHA256" "$INPUTS_A" "$NEW/root-a" > "$NEW/a.json"
cargo kiri sdk build "$LOCK" "$APPROVED_SHA256" "$INPUTS_B" "$NEW/root-b" > "$NEW/b.json"
cmp "$NEW/a.json" "$NEW/b.json"
cargo kiri sdk verify "$LOCK" "$APPROVED_SHA256" "$NEW/root-a"
cargo kiri sdk verify "$LOCK" "$APPROVED_SHA256" "$NEW/root-b"
```

Use two independent preparations of the same upstream inputs for A and B. Destinations must be absent, with existing private parents outside the input directories. Kiri hashes the sources, copies into new files, normalizes timestamps to Unix 1700000000 and permissions to 0755 for directories and executables or 0644 for data, verifies the staged tree, then renames without replacement. Relative symlinks retain their exact targets. The root SHA-256 covers the recipe, fixed epoch and sorted path records (directories, links, or normalized mode plus file size and SHA-256). Host inode numbers, ownership, access times, hard-link topology and extended attributes are not part of this logical digest. File copies do not preserve input ACLs or capabilities. Use a clean staging filesystem without inherited ACLs. This is not a reproducible filesystem image hash or a signature.

## From an ordinary checkout: propose a project recipe

Use an installed, trusted **absolute** `cargo-kiri` binary (`KIRI` below), not `cargo run` or a rustup proxy. From the checkout root, the opt-in command is:

```sh
"$KIRI" sdk checkout > "$REVIEW/project.json"
# Or select a nested workspace and its own Cargo.lock:
"$KIRI" sdk checkout path/to/workspace > "$REVIEW/other.json"
```

This works without any SDK supplies. It reads current working files, including uncommitted edits. It reads only named Cargo manifests, the selected lock and the nearest `rust-toolchain.toml` **within** the checkout. It never invokes Git, Cargo, rustup, a build script, a proc macro or any discovered program. No hooks, secrets, source archives, package downloads or writes to the checkout. Inspect the JSON: exact release, host target, requested components, SHA-256 of each input manifest/lock, local package directories, locked **archive** checksums and local packages with build scripts. It is an SDK ingredient list, not a source digest, resolved feature graph, reproducible artifact promise or test verdict.

V1 supports a numeric Rust release, crates.io locks v3/v4, a package or literal workspace members and in-checkout path dependencies (including inherited dependencies). Start at the enclosing checkout root, not a member directory with an inherited toolchain. Globs, outside paths, symlink directories, alternate registries, git, patches, workspace redirects and checkout Cargo config require explicit review/a different recipe. No guessing a release from minimum `rust-version`. Do not remove config or dependencies to turn a rejection green. Lockfiles include non-selected platforms/features. The recipe does not guess which crates need native libraries; it never infers behavior from a crate name. Review registry and local build scripts, proc macros, explicit source paths, generated files and test fixtures separately; static discovery doesn't inventory their data or tools.

### Bind verified local supplies

1. Prepare and independently approve the two-component SDK lock above for the requested native release. Build and verify the new root. A reviewed candidate `sdk lock` is not its own trust anchor.
2. Provide an immutable, separately prepared **versioned Cargo directory source for just the selected lock**, with exactly `name-version/` directories and `.cargo-checksum.json` plus the declared files. No symlinks, extra files/directories, credentials or Cargo home. Prepare from independently checksum-verified `.crate` archives with a separately verified Cargo, or obtain this exact curated supply from your trusted preparer. A single union vendor directory for several different locks, an OCI export, a Cargo registry cache and a directory created by unpacking archives without checksum manifests are not interchangeable. No acquisition is performed here.
3. In the trusted preparation, propose and review a vendor pin; send the approved value separately from the consumer's checkout and supplies. Run the same proposal over an independent preparation and require byte-identical JSON. Set `WS=.` for the root:

```sh
"$KIRI" sdk checkout-vendor "$WS" "$VENDOR_A" > "$REVIEW/proposal-a.json"
"$KIRI" sdk checkout-vendor "$WS" "$VENDOR_B" > "$REVIEW/proposal-b.json"
cmp "$REVIEW/proposal-a.json" "$REVIEW/proposal-b.json"
# VENDOR_PIN is the separately approved proposed_vendor_tree_sha256, not the file hash.
"$KIRI" sdk checkout-verify "$WS" "$LOCK" "$SDK_LOCK_PIN" "$NEW/root-a" "$VENDOR_A" "$VENDOR_PIN" > "$NEW/recipe-a.json"
"$KIRI" sdk checkout-verify "$WS" "$LOCK" "$SDK_LOCK_PIN" "$NEW/root-b" "$VENDOR_B" "$VENDOR_PIN" > "$NEW/recipe-b.json"
cmp "$NEW/recipe-a.json" "$NEW/recipe-b.json"
```

Some upstream crates ship `.cargo/config.toml` or `.cargo/audit.toml`. Keep them in the vendor supply when listed in that package’s checksum manifest; stripping them changes the inventory. These are the only exceptions for `.cargo` anywhere in a vendor package: the spelling must match exactly from the package root, the parent must be a real directory, and the file must be regular with one hard link. Both files go through the ordinary per-file checksum and tree digest checks. Kiri never parses them or starts Cargo in a vendor directory. The qualification below starts Cargo in the reviewed project export and mounts the vendor separately. This exception does **not** permit checkout configuration, a Cargo home, or credentials. A matching self-declared checksum is not proof of archive provenance; verify the upstream supplies and obtain the approved logical pin independently.

For a known native feature scope, append required pkg-config module names (for example `gtk+-3.0`) to both `checkout-verify` commands. A missing `.pc` file in the three standard ARM64 `/usr` pkg-config directories fails with the missing module name; a present file still needs sandboxed `pkg-config`, compile and link probes. Verification rechecks the approved SDK lock **bytes**, reads back the assembled logical root, and checks each vendor package against the lock, checksum manifest, exact file set and approved logical vendor pin. Merely editing a vendored file and its own checksum manifest is insufficient. The vendor identity hashes sorted package names, archive checksums, relative paths, executable bits, file sizes and bytes (including checksum manifest bytes) in a versioned encoding. Ownership, directory modes, timestamps, ACLs and archive layout are not part of it. Stable private inputs without concurrent writers or submounts are prerequisites; these checks do not make a mutable host tree safe. The consumer must separately approve the project lock and exact qualification source. Nothing installs, mounts, publishes or merges the supplies. Keep root and vendor separate so a lock change doesn't require rebuilding Rust.

## Linux offline qualification: execute, do not infer

This is an **explicit execution** step after static discovery. Use an unprivileged ARM64 Linux disposable account with quotas and a trusted `/usr/bin/bwrap` that supports unprivileged user/network namespaces. Start from a reviewed, credential-free, immutable source export containing **only allowlisted build/test inputs**, not a bind of the working checkout, `.git`, home, target, caches, host `/usr` or arbitrary project directories. Review build scripts/tests before executing them. Keep host inputs immutable from verification through the last run; a read-only bind does not protect against a host writer. No network, registry, SDK download, cache lookup or host tool fallback. Host kernel, bwrap and the operator are still trusted.

Use a new private evidence directory outside all inputs. Set `ROOT` to the verified new SDK, `VENDOR` to the verified directory source, `EXPORT` to that reviewed export, `WS` to the literal workspace subdirectory (or `.`) and `RELEASE` to the exact `release` from the reviewed checkout recipe. From inside the **export root** rerun `checkout-verify` and compare the entire recipe with the approved `recipe-a.json`; a difference is a stop, not a reason to regenerate the pin. This checks recipe inputs, not the export's source authentication. In the following POSIX shell commands all tools used *inside* the sandbox must come from the verified SDK:

```sh
set -eu
umask 077
sdk_run() {
  /usr/bin/env -i /usr/bin/bwrap --unshare-all --die-with-parent --new-session --cap-drop ALL \
    --ro-bind "$ROOT" / --dev /dev --proc /proc --tmpfs /tmp --tmpfs /target --tmpfs /pilot \
    --ro-bind "$EXPORT" /src --ro-bind "$VENDOR" /pilot/vendor --chdir "/src/$WS" \
    --setenv PATH /opt/rust/bin:/usr/bin:/bin --setenv HOME /tmp/home --setenv TMPDIR /tmp \
    --setenv CARGO_HOME /tmp/cargo --setenv CARGO_TARGET_DIR /target --setenv CARGO_NET_OFFLINE true \
    --setenv RUSTC /opt/rust/bin/rustc --setenv RUSTDOC /opt/rust/bin/rustdoc \
    --setenv CC /usr/bin/cc --setenv AR /usr/bin/ar --setenv CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER /usr/bin/cc \
    --setenv LC_ALL C --setenv RELEASE "$RELEASE" -- "$@"
}
sdk_run /bin/sh -eu -c '
  /opt/rust/bin/rustc -vV
  /opt/rust/bin/rustc -vV | /usr/bin/grep -Fx "release: $RELEASE"
  /opt/rust/bin/rustc -vV | /usr/bin/grep -Fx "host: aarch64-unknown-linux-gnu"
  case "$(/opt/rust/bin/cargo -V)" in "cargo $RELEASE "*) ;; *) exit 1 ;; esac
  /usr/bin/cc --version; /usr/bin/ld --version
  printf "%s\n" "int answer(void) { return 42; }" > /tmp/answer.c
  /usr/bin/cc -c /tmp/answer.c -o /tmp/answer.o
  printf "%s\n" "extern \"C\" { fn answer() -> i32; } fn main() { assert_eq!(unsafe { answer() }, 42); }" > /tmp/probe.rs
  /opt/rust/bin/rustc -C linker=/usr/bin/cc -C link-arg=/tmp/answer.o /tmp/probe.rs -o /tmp/probe
  /tmp/probe
' > "$NEW/smoke.log" 2>&1
# When requested, also require the supplied /opt/rust/bin/{clippy-driver,rustfmt} --version.
# For a reviewed native requirement, e.g. gtk+-3.0, execute (inside the SDK):
# sdk_run /usr/bin/pkg-config --print-errors --exists gtk+-3.0
cold_cargo() {
  sdk_run /opt/rust/bin/cargo "$1" --locked --offline --workspace \
    --config 'source.crates-io.replace-with="kiri-vendor"' \
    --config 'source.kiri-vendor.directory="/pilot/vendor"'
}
cold_cargo build > "$NEW/build.log" 2>&1
cold_cargo test  > "$NEW/test.log" 2>&1
```

Each invocation gets a fresh empty target, temp and Cargo home. Require successful real C compilation, Rust linking **and execution**, then a clean build and an actual passing, nonzero test count for the agreed workspace/feature scope (not just `check` or `--no-run`). Preserve command, release/host, component and native probe results, approved recipe, source pin, scope, exit statuses and logs privately. Repeat with independent supplies; matching recipe/SDK identities are not a claim of bit-identical executables. On a missing linker, CRT, native header, `.pc` module, SDK utility or runtime library, identify it from the failing probe/log, provide a new curated and reviewed userspace, re-pin and repeat from cold. Do not mount host tools or install packages into the trial. Source writes, service/browser requirements, unsupported target/feature combinations or undeclared external data mean that scope is **not qualified**; design a separate explicit input/output recipe. Never treat a narrower passing run as full-workspace coverage.

## Runner proof

With the standalone dependencies already available offline, on an unprivileged ARM64 runner:

```sh
export CARGO_TARGET_DIR="$NEW/target"
cargo test --locked --offline --manifest-path "$SRC/Cargo.toml" --test sdk -- --nocapture
cargo build --locked --offline --manifest-path "$SRC/Cargo.toml" --release --bin cargo-kiri
export PATH="$CARGO_TARGET_DIR/release:$PATH"
cargo kiri sdk doctor
```

Require **three passing tests**, including `vendor_package_cargo_metadata_is_inert_and_pinned`, not a zero-test build on another architecture. Separate CLI processes compare independently created SDK and checkout supplies, locks, recipes and roots. Negative controls cover overwrite, escaping links, unpinned tools, changed manifests, missing packages, vendor content/metadata forgery, altered locks and extra recipe commands. Synthetic ELF headers deliberately cannot run. Repeat with real inputs and the offline execution procedure before claiming qualification.

## Boundary

The output is an ordinary user-owned directory, not an installed or immutable sandbox. This command does not mount, seal, register, execute or publish it. Existing build mode still expects a separately provisioned read-only SDK and vendor source. Do not substitute an OCI identity, transport/archive checksum, logical SDK root or vendor-tree digest for one another or for the existing runner SDK pin. Checkout preflight does not acquire or authenticate upstream distributions, export a project, or switch existing builds to this SDK. The offline qualification above uses an explicitly supplied directory source; updating the project's Cargo.lock need not rebuild the toolchain.
