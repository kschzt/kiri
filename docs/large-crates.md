# Large crates

After an edit, rustc reuses the state of the last compile. In a large crate that can still take several seconds, with plain Cargo and with Kiri. Kiri can bring rustc's state to a new machine, but rustc decides how much of it still counts. This page says what makes state count for less, and how to find out what matters in your crate.

The numbers are from `ruff_linter`, a crate with about 1,000 source files, with plain Cargo, Rust 1.100.1 and a kept target folder. They are not a rule for every crate: measure your own.

## What always runs

Macro expansion, name resolution and writing the new state run in every compile. So do Clippy's own lints: state saves Clippy only the type and borrow checks.

`cargo check` on `ruff_linter` takes 2.2 s when a file was only touched, and 6.3 s without state. No edit gets below the first number, however small it is.

## New implementations of common traits

rustc keeps the implementations of a trait as one list. A function that looked something up in it depends on the whole list, so one more implementation makes rustc check that function again, even if nobody uses the new type yet.

We added one item to `ruff_linter` and ran `cargo check`. Medians of three rounds:

| Added | `cargo check` |
|---|---:|
| a function | 2.6 s |
| a type without any implementation | 2.6 s |
| a type with `Serialize` | 2.6 s |
| with `Debug` | 2.6 s |
| with `Clone` | 2.8 s |
| with `Default` | 2.8 s |
| with `Display` | 3.0 s |
| with `From<…> for String` | 3.0 s |
| with `PartialEq` | 3.2 s |

So the worst of these cost about 0.6 s more than a function. Which trait costs the most depends on how often the crate looks it up. In a crate that uses `?`, `.into()` or `==` in more of its functions, the difference can be larger.

If an edit like this is slow in your crate:

- **Derive what you use.** `#[derive(Debug, Clone, PartialEq, Eq)]` out of habit isn't free.
- **A named method can replace a conversion,** for example `fn message(self) -> String` instead of `impl From<Refusal> for String`.
- **`matches!` can replace `PartialEq`** for a type that is compared in one or two places.

## More codegen units

For an incremental build rustc makes units of machine code from the modules of a crate, but at most 256. With more modules it merges the smallest ones, and an edit can then change which ones are merged. You can allow more:

```toml
[profile.dev.package.my-large-crate]
codegen-units = 10000
```

The `test` profile takes this over from `dev`.

**Measure before you keep it.** In `ruff_linter` it gained nothing: an edit took 3.3 s either way, and a build without state took 15.6 s instead of 14.6 s. It can only help if the time goes into `LLVM_passes`, see below. At optimization level 1 and above, more units can also mean slower programs.

## Smaller crates

rustc checks one crate mostly on one core. Two crates that don't depend on each other are checked side by side, and a change in one leaves the other alone. If a crate's tests are larger than its code, look at the tests first.

## Find out what your crate does

`RUSTC_BOOTSTRAP=1` allows unstable flags for one measurement. Don't build with it otherwise.

```sh
RUSTC_BOOTSTRAP=1 cargo rustc -p my-large-crate --profile test --lib -- -Ztime-passes
```

Run it, make an edit, and run it again. If `type_check_crate` and `MIR_borrow_checking` take about as long as the first time, a trait is the likely reason. If `LLVM_passes` does, try more units.
