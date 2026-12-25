#!/usr/bin/env python3
"""Turn nextest's JUnit files into the lists of the tests that passed and failed (#4364).

Usage: passed-tests.py OUT_DIR JUNIT...

One JUnit file per CI test partition, any number of them.

Writes OUT_DIR/passed-tests.txt and OUT_DIR/failed-tests.txt, one `<binary ID> <test name>` per
line, sorted. CI uploads the folder as the `passed-tests` artifact, and
.conductor/scripts/ci-check-result.sh --report reads it (pipeline/README.md, "What CI already
ran"). A test that failed in any file is only in the failed list. A skipped test is in neither.

Exits 1 and writes nothing when a file can't be read, or when a test has no usable name: a
missing list makes the merge workflow run the tests, a wrong one would skip them.
"""

import os
import sys
import xml.etree.ElementTree as ET


def results(path):
    """Yield (`<binary ID> <test name>`, passed) of each test of a JUnit file that ran."""
    for case in ET.parse(path).getroot().iter("testcase"):
        binary, name = case.get("classname") or "", case.get("name") or ""
        if not binary or not name.strip() or any(c.isspace() for c in binary) or "\n" in name:
            raise ValueError(f"a test without a usable name: {binary!r} {name!r}")
        if case.find("skipped") is not None:
            continue
        # A flaky test that passed in the end has flakyFailure, not failure.
        failed = case.find("failure") is not None or case.find("error") is not None
        yield f"{binary} {name}", not failed


def main(argv):
    if len(argv) < 3:
        print("usage: passed-tests.py OUT_DIR JUNIT...", file=sys.stderr)
        return 1
    passed, failed = set(), set()
    for path in argv[2:]:
        try:
            for test, ok in results(path):
                (passed if ok else failed).add(test)
        except (OSError, ValueError, ET.ParseError) as e:
            print(f"passed-tests: {path}: {e}", file=sys.stderr)
            return 1
    os.makedirs(argv[1], exist_ok=True)
    for file, tests in (("passed-tests.txt", passed - failed), ("failed-tests.txt", failed)):
        with open(os.path.join(argv[1], file), "w", encoding="utf-8") as f:
            f.writelines(f"{t}\n" for t in sorted(tests))
    print(f"{len(passed - failed)} tests passed, {len(failed)} failed")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
