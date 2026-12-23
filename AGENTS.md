# Working on Kiri

Kiri makes any Rust project build faster, with or without remote workers. Great architecture compounds: choose the better design over the quick patch, and leave the code simpler than you found it.

Read [how Kiri builds a result](docs/architecture.md) first. It is the design everything here serves, and the [principles](docs/principles.md) give the reasons. The [roadmap](ROADMAP.md) has the order of work, the [results](docs/results.md) what has been measured.

## What holds for every change

- **Kiri owns the build session.** `kiri build` and `cargo kiri build` are one program. It starts the project's own Cargo once, answers every compile, and stays until the result is delivered. The compiler wrapper alone is the small case of the same design.
- **Cargo decides what to build.** Kiri has no scheduler or resolver and never changes what a command builds. Optimization levels and the like belong in Cargo's configuration.
- **One mode, one pipeline, one set of keys.** The whole request is looked up first, then each command. A miss runs here or on any standard REAPI worker, and is stored under the same key either way. Don't add a second path beside the pipeline.
- **It works for any project.** Never decide on a crate, package or path name, and never tune for one workspace. If only one user's machines need a setting, it doesn't belong here.
- **A wrong result is the one thing that must not happen.** Every key input names the wrong result it prevents. If none does, leave it out. If two builds can differ in something that changes the output, it goes in.
- **A cache problem is not a build problem.** A missing, damaged or unreachable entry is a miss: build it.
- **Don't add restrictions nobody asked for.** No roles, policies, permission checks or refusals to be safe. Don't put credentials in output, logs or stored results.
- **Completeness first.** What can't be cached or run remotely limits everything else. Speed follows from it, and tuning comes last.

## Make a change

1. Start with a Cargo command and an edit, on a public project. Say what Cargo does and what Kiri should do. [CONTRIBUTING.md](CONTRIBUTING.md) shows where each decision is made and which checks to run.
2. Test a hit **and** an edit that must miss. A test that should fail must still fail by name. Building a test program is not running it: tests always run afresh.
3. For a refactoring, show that keys are unchanged: the old version restores what the new one stored, and the reverse.
4. For a speed claim, run the original workload again and [measure it properly](docs/measuring.md), against Cargo at its best, both with an empty target and with a warm one. Put the numbers in the [results](docs/results.md), also when Kiri loses.
5. Before deleting code, list what a user could do with it. Each item must still work or be meant to go.

## Land it

Use a focused PR with the required checks, and update the pages it makes wrong in the same PR. Until 1.0 is released, the guides describe 1.0 and the [roadmap](ROADMAP.md) lists what the main branch still lacks. When you land something from that list, take it off. Anything else a page says must be true of the merged code. This repository is public: no private source, project names, hosts, paths or credentials in code, tests, commits or reports. Releases need the maintainer's explicit yes.
