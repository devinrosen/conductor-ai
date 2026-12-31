#!/usr/bin/env python3
"""Time the test build after a one-line edit, at a commit (#4710).

Usage: scripts/measure-rebuild.py COMMIT

Shows what an edit in each part of conductor costs, to compare a commit from before a split of a
crate with one from after it (docs/development.md, "What a change compiles").

It clones this checkout at COMMIT into a temp folder with its own target/, builds the tests once
without measuring, then for each file of EDITS appends one line and builds again, twice. It prints
a Markdown table with the seconds of each build and the load averages just before it, and per edit,
from its second build, cargo's `Compiling` lines and the ten slowest pieces of `--timings`. A
piece's time is how long it took itself; pieces run side by side, so the times don't add up to the
total.

Run it with nothing else building. The clone is removed at the end; it needs about 10 GB while it
runs. Exits 1 when a build fails or cargo's timings page can't be read.
"""

import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time

BUILD = ["cargo", "test", "--workspace", "--no-run", "--features", "conductor-core/test-helpers"]
VERIFY = "src/pipeline/verify_run/mod.rs"
# What is edited, and the places its file may have: the first that exists is taken.
EDITS = [
    ("conductor-base", ["conductor-base/src/text_util.rs"]),
    ("verify", [f"conductor-verify/{VERIFY}", f"conductor-core/{VERIFY}"]),
    ("queue", ["conductor-core/src/queue/mod.rs"]),
]
ROUNDS = 2
SLOWEST = 10


def stop(message):
    sys.exit(f"measure-rebuild: {message}")


def git(*args):
    done = subprocess.run(["git", *args], capture_output=True, text=True)
    if done.returncode != 0:
        stop(f"git {' '.join(args)}: {done.stderr.strip()}")
    return done.stdout.strip()


def build(tree, *more):
    """Build the tests in `tree`; return the seconds and cargo's messages."""
    env = {k: v for k, v in os.environ.items()
           if k not in ("CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR")}
    env["CARGO_TERM_COLOR"] = "never"
    start = time.monotonic()
    done = subprocess.run([*BUILD, *more], cwd=tree, env=env, text=True,
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    seconds = time.monotonic() - start
    if done.returncode != 0:
        print(done.stdout, file=sys.stderr)
        stop("the build failed (its output is above)")
    return seconds, done.stdout


def compiled(output):
    """The names of cargo's `Compiling` lines, in their order."""
    return re.findall(r"^\s*Compiling (\S+) v", output, re.M)


def kind_of(target):
    """What a unit of the timings page is, from its `target`, such as ` all "test" (test)`."""
    if not target.strip():
        return "library"
    found = re.fullmatch(r'\s*(.+?) "([\w-]+)"( \(test\))?\s*', target)
    if not found:
        return target.strip()
    name, kind, test = found.groups()
    if kind == "lib":
        return "unit tests" if test else "library"
    if kind == "test":
        return f"test program `{name}`"
    return f"{'tests of ' if test else ''}{kind} `{name}`"


def slowest(tree):
    """The slowest units of the last `--timings` build: (seconds, crate, kind)."""
    path = os.path.join(tree, "target/cargo-timings/cargo-timing.html")
    try:
        with open(path, encoding="utf-8") as page:
            text = page.read()
        start = re.search(r"\bconst UNIT_DATA = ", text)
        if not start:
            raise ValueError("it has no UNIT_DATA")
        units, _ = json.JSONDecoder().raw_decode(text, start.end())
        pieces = [(float(u["duration"]), u["name"], kind_of(u["target"])) for u in units]
        if not pieces:
            raise ValueError("its UNIT_DATA is empty")
    except (OSError, ValueError, KeyError, TypeError) as e:
        stop(f"can't read cargo's timings page {path}: {e}")
    return sorted(pieces, reverse=True)[:SLOWEST]


def measure(tree, commit):
    print(f"## {commit}, {platform.system()} {platform.machine()}, {os.cpu_count()} cores\n",
          flush=True)
    seconds, _ = build(tree)
    print(f"First build, from nothing (not part of the comparison): {seconds:.0f} s\n", flush=True)
    rows, details = [], []
    line = 0
    for name, places in EDITS:
        file = next((p for p in places if os.path.isfile(os.path.join(tree, p))), None)
        if file is None:
            stop(f"no file to edit for {name}: {', '.join(places)}")
        for _ in range(ROUNDS):
            line += 1
            with open(os.path.join(tree, file), "a", encoding="utf-8") as source:
                source.write(f"const _: u32 = {line};\n")
            load = " ".join(f"{x:.1f}" for x in os.getloadavg())
            seconds, output = build(tree, "--timings")
            if not compiled(output):
                stop(f"an edit in {file} compiled nothing")
            rows.append(f"| {name} | `{file}` | {seconds:.1f} | {load} |")
        details.append(f"### Edit in `{file}`\n\nCompiling: {', '.join(compiled(output))}\n\n"
                       "| s | crate | piece |\n|---|---|---|")
        details += [f"| {s:.1f} | {crate} | {kind} |" for s, crate, kind in slowest(tree)]
        details.append("")
    print("| edit in | file | s | load averages before |\n|---|---|---|---|")
    print("\n".join(rows) + "\n")
    print("\n".join(details), flush=True)


def main():
    if len(sys.argv) != 2 or sys.argv[1].startswith("-"):
        sys.exit(__doc__)
    commit = git("rev-parse", "--verify", f"{sys.argv[1]}^{{commit}}")
    top = git("rev-parse", "--show-toplevel")
    folder = tempfile.mkdtemp(prefix="measure-rebuild.")
    try:
        tree = os.path.join(folder, "tree")
        git("clone", "-q", "--shared", "--no-checkout", top, tree)
        git("-C", tree, "checkout", "-q", "--detach", commit)
        measure(tree, commit[:8])
    finally:
        shutil.rmtree(folder, ignore_errors=True)


if __name__ == "__main__":
    main()
