#!/usr/bin/env python3
"""How much of what Cargo does can Kiri restore? Asks a list of public projects (Linux).

  scripts/check-projects.py WORKER scripts/check-projects.toml WORKDIR
      [--only NAME]... [--quick] [--jobs N] [--times ROUNDS]
  scripts/check-projects.py --report WORKDIR

For each project and each of build, test, check, clippy and build --release: plain Cargo in
an empty target, then Kiri twice, each time in an empty target. Everything Cargo starts in
the second Kiri build is either restored or a gap, and a gap costs what plain Cargo spent on
that action. After a one-line edit only actions that plain Cargo repeats in a kept target
may run. Exit codes, messages, products and test verdicts must be those of plain Cargo, also
with a test that fails on purpose. Without incremental compilation every file in the target
directory must also have the same bytes, unless two plain builds already differ in it.
--quick does only build and one edit. --times also repeats builds in an empty target and edits
in a kept one, plain Cargo and Kiri in turn, for a quiet machine. The exit code is 1 if
anything differs from plain Cargo, or if build restores a smaller share of its actions than the
list expects of that project.

The arm "kiri" leaves Cargo's settings as a developer has them. The arm "no-incremental" sets
CARGO_INCREMENTAL=0. Each has its own store. The network is used only to fetch.
WORKDIR/results has every action and the compiler output.
"""
import argparse, collections, hashlib, json, os, platform, re, shlex, shutil, statistics, subprocess, sys, time, tomllib
from pathlib import Path

COMMANDS = {"build": "build", "test": "test --no-fail-fast", "check": "check", "clippy": "clippy", "release": "build --release"}
ARMS = ("kiri", "no-incremental")
EDITED = 0
PROBLEMS = []


def command(spec, name):
    return shlex.split(spec.get(name) or COMMANDS[name] + " " + spec.get("select", ""))


# ---- what Cargo started ----

def actions(log, tree):
    """Every compile, script run and doctest in the output of `cargo -v`."""
    found = []
    for line in re.findall(r"^\s+Running `(.*)`$", log, re.M):
        try:
            a = shlex.split(line)
        except ValueError:
            continue
        while a and re.match(r"\w+=", a[0]):
            a.pop(0)
        program = Path(a[0])
        after = lambda k: next((a[i + 1] for i in range(len(a) - 1) if a[i] == k), "")
        if re.match(r"build[-_]script", program.name):
            parent = program.parent.parent.parent if program.parent.name == "out" else program.parent
            found.append(dict(kind="script run", name=re.sub(r"-[0-9a-f]{16}$", "", parent.name), input="", why=None))
        elif program.name == "rustdoc":
            found.append(dict(kind="doctest" if "--test" in a else "rustdoc", name=after("--crate-name"), input="", why="rustdoc is not wrapped"))
        elif "--crate-name" in a:
            source = next((w for w in a if w.endswith(".rs") and not w.startswith("-")), "")
            types = [a[i + 1] for i in range(len(a) - 1) if a[i] == "--crate-type"]
            linked = any("link" in w for w in a if w.startswith("--emit="))
            name = after("--crate-name")
            kind = ("clippy" if any(Path(w).name == "clippy-driver" for w in a[:3]) else "check" if not linked
                    else "test executable" if "--test" in a else "build script" if re.match(r"build_script_", name)
                    else "library" if types in (["lib"], ["rlib"]) else "macro" if types == ["proc-macro"]
                    else "binary" if types == ["bin"] else "+".join(types))
            package = Path(after("--out-dir").removesuffix("/out"))
            package = package.parent.name if re.fullmatch(r"[0-9a-f]{16}", package.name) else re.sub(r"-[0-9a-f]{16}$", "", package.name)
            found.append(dict(kind=kind, name=name, input=source.replace(f"{tree}/", ""), package=package, test="--test" in a, why=refused(a)))
    return found


def refused(a):
    """The worker does not report commands it never tries, so say it here."""
    codegen = [a[i + 1] for i in range(len(a) - 1) if a[i] == "-C"] + [w[2:] for w in a if re.match(r"-C.", w)]
    if "--target" in a and not a[a.index("--target") + 1].startswith(platform.machine() + "-unknown-linux-"):
        return "--target for another platform"
    for c in codegen:
        if re.match(r"split-debuginfo=(?!off)|profile-|save-temps|llvm-args|remark|passes", c):
            return "codegen option " + c.split("=/")[0]
    odd = [w for w in a if re.match(r"-Z.", w)]
    odd += [f"-Z {a[i + 1]}" for i in range(len(a) - 1) if a[i] == "-Z"]
    odd = [w for w in odd if not re.fullmatch(r"-Z ?(threads=.*|embed-metadata=no)", w)]
    return "unstable option " + " ".join(odd) if odd else None


def costs(tree, log):
    """Seconds per action from Cargo's own report, as a list of (package, target, mode, seconds)."""
    try:
        html = (tree / "target/cargo-timings/cargo-timing.html").read_text()
        data = json.JSONDecoder().raw_decode(html[html.index("UNIT_DATA = ") + 12:])[0]
    except (OSError, ValueError):
        data = []
    return [[u["name"], u["target"], u["mode"], u["duration"]] for u in sorted(data, key=lambda u: u["start"])]


def price(found, units):
    """Give each action its seconds. Both lists are in the order Cargo started them."""
    same = lambda s: s.replace("-", "_")
    left = list(units)
    for x in found:
        def fits(u):
            package, target, mode, _ = u
            if x["kind"] == "script run":
                return "(run)" in target and package == x["name"]
            if x["name"].startswith("build_script_"):
                return "build-script" in target and "(run)" not in target and package == x.get("package", package)
            if "build-script" in target or "(run)" in target:
                return False
            library = not re.search(r"\w", re.sub(r"\(\w+\)|\blib\b", "", target))
            named = same(x["name"]) in same(target).replace('"', " ").split() or library and same(package) in (same(x["name"]), same(x["package"]))
            return named and x.get("test", False) == ("test" in target.replace(x["name"], "") or mode == "test")
        u = next((u for u in left if fits(u)), None)
        if u:
            left.remove(u)
        x["seconds"] = u[3] if u else None
    # A library can have another name than its package, and older Cargo does not show the package.
    for x in found:
        if x["seconds"] is None:
            u = next((u for u in left if x["kind"] not in ("script run", "doctest", "rustdoc") and "build-script" not in u[1]), None)
            x["seconds"] = u[3] if u else 0.0
            if u:
                left.remove(u)
    return sum(u[3] for u in left)


# ---- builds ----

class Project:
    def __init__(self, spec, opt):
        self.spec, self.opt, self.name = spec, opt, spec["name"]
        self.dir, self.logs = opt.work / self.name, opt.work / "results" / self.name
        self.why, self.stored = {a: {} for a in ARMS}, {a: set() for a in ARMS}

    def tree(self, arm):
        # "plain-here" is plain Cargo at Kiri's path, because compiled files contain paths.
        return self.dir / ("plain" if arm == "plain" else "cache")

    def at(self, arm):
        return self.tree(arm) / self.spec.get("dir", ".")

    def prepare(self):
        for arm in ARMS:
            shutil.rmtree(self.dir / arm, ignore_errors=True)
            (self.dir / arm / "store").mkdir(parents=True, mode=0o700)
        shutil.rmtree(self.logs, ignore_errors=True)
        self.logs.mkdir(parents=True)
        for arm in ("plain", ARMS[0]):
            t, git = self.tree(arm), ["git", "-C", str(self.tree(arm))]
            if not t.exists():
                subprocess.run(["git", "init", "-q", t], check=True)
                subprocess.run([*git, "fetch", "-q", "--depth=1", self.spec["url"], self.spec["rev"]], check=True)
                subprocess.run([*git, "checkout", "-q", "FETCH_HEAD"], check=True)
                subprocess.run([*git, "submodule", "-q", "update", "--init", "--depth=1", "--recursive"], check=True)
            subprocess.run([*git, "checkout", "-q", "."], check=True)
            if arm != "plain":  # without a lock file in the project, resolve alike in both
                shutil.copy(self.at("plain") / self.lock, self.at(arm) / self.lock)
            subprocess.run(["cargo", "fetch", "-q"], cwd=self.at(arm), env=self.env("plain") | {"CARGO_NET_OFFLINE": "false"}, check=True)
            if arm == "plain":
                found = next(d for d in (self.at(arm), *self.at(arm).parents) if (d / "Cargo.lock").exists())
                self.lock = os.path.relpath(found / "Cargo.lock", self.at(arm))

        version = subprocess.run(["rustc", "--version"], cwd=self.at("plain"), env=self.env("plain"), check=True, capture_output=True, text=True).stdout
        self.rustc = re.sub(r"rustc (\S+) \(\w+ (\S+)\)\s*", lambda m: m[1] + (f" {m[2]}" if "nightly" in m[1] else ""), version)

    lock = "Cargo.lock"

    def env(self, arm):
        e = {k: v for k, v in os.environ.items() if not k.startswith(("KIRI_", "RUSTC", "CARGO_"))}
        e |= {"CARGO_HOME": os.environ.get("CARGO_HOME", str(Path.home() / ".cargo")), "CARGO_TERM_COLOR": "never", "CARGO_NET_OFFLINE": "true"}
        e |= {k: v.replace("$WORK", str(self.opt.work)) for k, v in self.spec.get("env", {}).items()}
        if not arm.startswith("plain"):
            e |= {"RUSTC_WRAPPER": str(self.opt.worker), "RUSTC": shutil.which("rustc"),
                  "KIRI_STORE_URL": f"file://{self.dir}/{arm}/store",
                  "KIRI_NATIVE_METRICS": f"{self.dir}/metrics"}
        if arm in ("no-incremental", "plain-here"):
            e["CARGO_INCREMENTAL"] = "0"
        return e

    def edit(self, file, text=None):
        """The same edit in both checkouts, with a time later than any earlier build."""
        global EDITED
        EDITED += 1
        name = f"edited_{os.getpid()}_{EDITED}"
        rust = f"\n#[allow(dead_code)]\nfn {name}() -> u32 {{ {EDITED} }}\n"
        time.sleep(1.1)
        for arm in ("plain", ARMS[0]):
            with open(self.tree(arm) / file, "a") as f:
                f.write(f"\nint {name}(void) {{ return {EDITED}; }}\n" if file.endswith(".c") else text or rust)

    def revert(self):
        time.sleep(1.1)
        for arm in ("plain", ARMS[0]):
            subprocess.run(["git", "-C", self.tree(arm), "checkout", "-q", "."], check=True)

    def run(self, state, arm, args, empty=True):
        """One Cargo command. Returns its row, with every action Cargo started."""
        here, metrics, log = self.at(arm), self.dir / "metrics", self.logs / f"{state}.{arm}.log"
        if empty:
            shutil.rmtree(here / "target", ignore_errors=True)
        metrics.unlink(missing_ok=True)
        cut = args.index("--") if "--" in args else len(args)
        args = args[:cut] + ["-v", "--timings", *(["-j", str(self.opt.jobs)] if self.opt.jobs else [])] + args[cut:]
        began = time.monotonic()
        with open(log, "w") as f:
            code = subprocess.run(["cargo", *args], cwd=here, env=self.env(arm), stdout=f, stderr=subprocess.STDOUT).returncode
        wall = time.monotonic() - began
        while self.uploading():
            time.sleep(0.1)
        text = log.read_text(errors="replace")
        found = actions(text, self.tree(arm))
        row = dict(project=self.name, state=state, arm=arm, rustc=self.rustc, cores=self.opt.jobs or len(os.sched_getaffinity(0)), exit=code, wall=round(wall, 2),
                   upload_tail=round(time.monotonic() - began - wall, 2), said=re.findall(r"^kiri: .*", text, re.M),
                   tests=sorted(f"{n} {v}" for n, v in re.findall(r"^test (.+?) \.\.\. (ok|FAILED|ignored)", text, re.M)),
                   messages=sorted(set(re.findall(r"^(?:warning|error).*", text.replace(str(self.tree(arm)), ""), re.M))),
                   products=sorted(str(p.relative_to(here)) for d in ("*", "*/examples", "*/*", "*/*/examples") for p in here.glob(f"target/{d}/*")
                                   if p.is_file() and p.parent.name not in ("deps", "incremental", "cargo-timings", "build") and not re.search(r"-[0-9a-f]{16}", p.name)))
        if arm.startswith("plain"):
            row["unpriced"] = round(price(found, costs(here, text)), 2)
            # Older editions compile each doctest while it runs, so this includes running them.
            sections = text.split("   Doc-tests ")[1:]
            spent = [sum(map(float, re.findall(r"(?:compilation took|finished in) ([\d.]+)s", t))) for t in sections]
            for x, seconds in zip([x for x in found if x["kind"] == "doctest"], spent):
                x["seconds"] = seconds
        else:
            self.explain(found, metrics, self.why[arm], self.stored[arm])
        row["actions"] = found
        with open(self.opt.work / "results" / f"{self.name}.jsonl", "a") as f:
            f.write(json.dumps(row) + "\n")
        kept = sum(x.get("restored", False) for x in found)
        print(f"{self.name:12} {state:14} {arm:14} exit {code} {wall:7.1f} s {len(found):4} actions {kept:4} restored", *row["said"][:1], flush=True)
        return row

    def uploading(self):
        for p in Path("/proc").glob("[0-9]*/exe"):
            try:
                if os.readlink(p) == str(self.opt.worker):
                    return True
            except OSError:
                pass
        return False

    def explain(self, found, metrics, why, stored):
        hits = collections.Counter()
        for line in metrics.read_text().splitlines() if metrics.exists() else []:
            e = json.loads(line)
            unit = (e["crate"], str(e.get("input")).replace(f"{self.tree(ARMS[0])}/", ""), e.get("role") == "test_harness") if e.get("crate") else (e.get("package"), "", False)
            if e["phase"] in ("library_hit", "script_hit"):
                hits[unit] += 1
            elif e["phase"].endswith("_published"):
                stored.add(unit)
                why.pop(unit, None)
            elif e.get("reason"):
                why[unit] = re.sub(r"/[^\s:,\"]+", "PATH", e["reason"])
        # The worker's word counts. The guessed reasons only decide between two actions on the
        # same source, such as a library that is both compiled and checked.
        for x in sorted(found, key=lambda x: x["why"] is not None):
            unit = (x["name"], x["input"], x.get("test", False))
            x["restored"] = hits[unit] > 0
            if x["restored"]:
                hits[unit] -= 1
                x["why"] = None
            else:
                x["why"] = x["why"] or why.get(unit) or ("stored before, but not found" if unit in stored else "no answer and no reason")


def problem(text):
    PROBLEMS.append(text)
    print(text, flush=True)


def compare(p, plain, mine):
    """Anything but time that differs from plain Cargo."""
    for what in ("exit", "tests", "messages", "products"):
        a, b = plain[what], mine[what]
        if a != b:
            only = f"plain {a}, kiri {b}" if what == "exit" else f"only plain {sorted(set(a) - set(b))[:4]}, only kiri {sorted(set(b) - set(a))[:4]}"
            problem(f"{p.name:12} {mine['state']:14} {mine['arm']:14} DIFFERENT {what}: {only}")
    if plain["tests"]:
        print(f"{p.name:12} {mine['state']:14} {mine['arm']:14} compared {len(plain['tests'])} tests", flush=True)


def digests(target):
    paths, programs = [], {}
    # Older Cargo has two names for a script, build-script-build and build_script_build-HASH.
    crate = lambda path: (path.parent, re.sub(r"[-_][0-9a-f]{16}$", "", path.name).replace("-", "_"))
    for folder, inner, files in os.walk(target):
        inner[:] = [d for d in inner if d not in ("incremental", ".fingerprint", "cargo-timings")]
        for path in (Path(folder, f) for f in files if f != ".rustc_info.json"):
            # Kiri puts a launcher in a build script's place and the script beside it.
            if path.name.endswith(".program"):
                programs[crate(path.with_suffix(""))] = path
            elif not path.is_symlink():
                paths.append(path)
    found = {}
    for path in paths:
        content = programs.get(crate(path), path).read_bytes()
        if path.name in ("stdout", "stderr", "output"):
            # Scripts that compile C in parallel print the same lines in any order.
            content = b"\n".join(sorted(content.splitlines()))
        found[str(path.relative_to(target))] = hashlib.sha256(content).hexdigest()
    return found


def compare_bytes(p, state, args, arm="no-incremental"):
    """Plain Cargo twice and Kiri once, at the same path."""
    target, builds = p.at(arm) / "target", []
    for side in ("plain-here", "plain-here", arm):
        p.run("bytes-" + state, side, args)
        builds.append(digests(target))
    one, two, mine = builds
    alike = {f for f in one if one[f] == two.get(f)}
    changed = sorted(f for f in alike if one[f] != mine.get(f))
    if changed:  # Keep both versions, and see whether plain Cargo stays with its own.
        kept = p.logs / f"different-{state}"
        for side in ("kiri", "plain"):
            if side == "plain":
                p.run("bytes-" + state, "plain-here", args)
                three = digests(target)
            for f in changed[:20]:
                if (target / f).exists():
                    (kept / side / f).parent.mkdir(parents=True, exist_ok=True)
                    shutil.copy(target / f, kept / side / f)
        alike -= {f for f in changed if three.get(f) != one[f]}
        changed = [f for f in changed if f in alike]
    row = dict(project=p.name, state=state, arm="bytes", same=len(alike) - len(changed), different=changed, varies=sorted(one.keys() ^ two.keys() | one.keys() - alike))
    with open(p.opt.work / "results" / f"{p.name}.jsonl", "a") as f:
        f.write(json.dumps(row) + "\n")
    print(f"{p.name:12} {state:14} bytes: {row['same']} files same, {len(row['varies'])} vary in plain Cargo {row['varies'][:3]}", flush=True)
    if changed:
        problem(f"{p.name:12} {state:14} bytes: {len(changed)} files DIFFERENT {changed[:5]}")


def survey(p):
    s = p.spec
    p.prepare()
    for name in ["build"] if p.opt.quick else COMMANDS:
        if name in s.get("skip", []):
            continue
        # A release build is not incremental, so both arms would be alike.
        arms = ARMS[:1] if name == "release" else ARMS
        plain = p.run(name, "plain", command(s, name))
        for arm in arms:
            compare(p, plain, p.run(name + "-fill", arm, command(s, name)))
            again = p.run(name, arm, command(s, name))
            compare(p, plain, again)
            share = 100 * sum(x["restored"] for x in again["actions"]) / max(1, len(again["actions"]))
            wanted = s.get("restores", {}).get(arm, 1) if name == "build" else 1
            if share < wanted:
                problem(f"{p.name:12} {name:14} {arm:14} only {share:.0f}% of the actions restored, expected {wanted}%")
        if name in ("build", "release"):
            compare_bytes(p, name, command(s, name), arms[-1])
        if name == "test":
            p.edit(s.get("red", s["leaf"]), "\n#[cfg(test)]\n#[test]\nfn red_on_purpose() { panic!() }\n")
            compare(p, p.run("test-red", "plain", command(s, name)), p.run("test-red", ARMS[0], command(s, name)))
            p.revert()
    build = command(s, "build") if p.opt.quick or "test" in s.get("skip", []) else command(s, "test") + ["--no-run"]
    for where in ["deep"] if p.opt.quick else ("leaf", "deep", "native"):
        if where in s:
            p.run("prime", "plain", build)
            p.edit(s[where])
            plain = p.run("edit-" + where, "plain", build, empty=False)
            for arm in ARMS:
                compare(p, plain, p.run("edit-" + where, arm, build))
            compare_bytes(p, "edit-" + where, command(s, "build"))
            p.revert()
    # Both with Cargo's own settings.
    sides = ("plain", ARMS[0])
    for i in range(p.opt.times):
        for side in sides[:: 1 if i % 2 else -1]:
            p.run("new", side, command(s, "build"))
    # A folder that was just restored has no compiler state, so its first edits count apart.
    for i in range(p.opt.times + 1 if p.opt.times else 0):
        for where in ("leaf", "deep"):
            p.edit(s[where])
            for side in sides[:: 1 if i % 2 else -1]:
                p.run(f"{'kept' if i else 'first'}-{where}", side, command(s, "build"), empty=False)
    p.revert()
    for arm in sides:
        shutil.rmtree(p.at(arm) / "target", ignore_errors=True)


# ---- report ----

def timed(files):
    """The repeated runs of --times, except edits that Cargo had nothing to do for."""
    walls = collections.defaultdict(lambda: ([], []))
    for r in (json.loads(line) for f in files for line in f):
        if re.match("new|first-|kept-", r["state"]) and r["actions"]:
            walls[r["project"], r["state"], r["cores"]][r["arm"] != "plain"].append(r["wall"])
    if walls:
        print("\n## Seconds, median and every run\n\n| project | build | cores | plain Cargo | Kiri |\n|---|---|---:|---:|---:|")
    for (project, state, cores), sides in walls.items():
        cells = (f"{statistics.median(v):.1f} ({', '.join(f'{x:.1f}' for x in v)})" for v in sides)
        print(f"| {project} | {state} | {cores} |", " | ".join(cells), "|")


def report(work):
    files = [f.read_text().splitlines() for f in sorted((work / "results").glob("*.jsonl"))]
    projects = [{(r["state"], r["arm"]): r for r in map(json.loads, lines)} for lines in files]
    states = [*COMMANDS, "edit-leaf", "edit-deep", "edit-native"]
    print("\n## Bytes, against two plain builds at the same path\n")
    print("| project | build | same | different | vary by themselves |\n|---|---|---:|---|---|")
    for rows in projects:
        for r in rows.values():
            if r["arm"] == "bytes":
                print(f"| {r['project']} | {r['state']} | {r['same']} | {len(r['different'])} {' '.join(r['different'][:3])} | {len(r['varies'])} {' '.join(r['varies'][:2])} |")
    timed(files)
    for arm in ARMS:
        gaps = collections.defaultdict(lambda: [0.0, 0, set(), ""])
        print("\n##", "Cargo's own settings" if arm == ARMS[0] else "With CARGO_INCREMENTAL=0")
        print("\nShare of plain Cargo's compile time that the second build restores (actions restored / started)\n")
        print("| project | rustc |", " | ".join(states), "|\n|---|---|" + "---:|" * len(states))
        for rows in projects:
            name = next(iter(rows.values()))["project"]
            compiler = next(iter(rows.values())).get("rustc", "")
            print(f"| {name} | {compiler} |", " | ".join(share(rows, state, arm, name, gaps) for state in states), "|")
        unknown = {r["project"]: r["unpriced"] for rows in projects for r in rows.values() if r.get("unpriced", 0) > 0.5}
        if unknown:
            print("\nSeconds of plain Cargo that belong to no action above:", unknown)
        print("\nGaps, largest cost first\n")
        print("| action | why it stayed local | projects | actions | plain seconds | example |\n|---|---|---:|---:|---:|---|")
        for (kind, why), (cost, n, where, example) in sorted(gaps.items(), key=lambda g: -g[1][0]):
            print(f"| {kind} | {why} | {len(where)} | {n} | {cost:.1f} | {example} |")


def share(rows, state, arm, project, gaps):
    mine, plain = rows.get((state, arm)), rows.get((state, "plain"))
    if not mine or not plain:
        return ""
    key = lambda x: (x["kind"], x["name"], x["input"])
    edited = state.startswith("edit")
    # After an edit plain Cargo runs few actions; the full build before it has the seconds.
    seconds = collections.defaultdict(float)
    for x in rows.get(("prime", "plain"), plain)["actions"] if edited else plain["actions"]:
        seconds[key(x)] = max(seconds[key(x)], x.get("seconds", 0.0))
    needed = {key(x) for x in plain["actions"]} if edited else set()
    counted = [x for x in mine["actions"] if key(x) not in needed]
    total = sum(seconds[key(x)] for x in counted)
    missed = [x for x in counted if not x["restored"]]
    for x in missed:
        g = gaps[x["kind"], x["why"]]
        g[0], g[1], g[3] = g[0] + seconds[key(x)], g[1] + 1, g[3] or f"{project} {x['name']}"
        g[2].add(project)
    lost = sum(seconds[key(x)] for x in missed)
    return (f"{100 * (1 - lost / total):.0f}% " if total else "") + f"({len(counted) - len(missed)}/{len(counted)})"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("worker", type=Path, nargs="?")
    ap.add_argument("list", type=Path, nargs="?")
    ap.add_argument("work", type=Path, nargs="?")
    ap.add_argument("--report", type=Path)
    ap.add_argument("--only", action="append")
    ap.add_argument("--quick", action="store_true")
    ap.add_argument("--jobs", type=int, help="default: Cargo's own")
    ap.add_argument("--times", type=int, default=0)
    opt = ap.parse_args()
    if opt.report:
        return report(opt.report)
    opt.worker, opt.work = opt.worker.resolve(), opt.work.resolve()
    for spec in tomllib.loads(opt.list.read_text())["project"]:
        if not opt.only or spec["name"] in opt.only:
            try:
                survey(Project(spec, opt))
            except Exception as e:
                problem(f"{spec['name']:12} stopped: {e!r}")
    report(opt.work)
    if PROBLEMS:
        sys.exit("\n" + "\n".join(PROBLEMS))


if __name__ == "__main__":
    main()
