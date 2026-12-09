#!/usr/bin/env python3
"""List the least-covered public functions of the ocp crate.

Reads an lcov file from `cargo llvm-cov --lcov` and the crate sources, finds
every `pub fn` (including `pub async fn` / `pub const fn`) in ocp/src, and
scores it by the instrumented lines inside its body. Prints a Markdown table
of the N least-covered functions (lowest line coverage first, then most missed
lines). Informational: exit status is 0 whatever the coverage is, and
non-zero only when no function matches the lcov report (path drift).

Usage: ocp-coverage-summary.py LCOV [SRC_DIR] [N]
"""

import os
import re
import sys

PUB_FN = re.compile(
    r"^\s*pub\s+(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?(?:extern\s+\"[^\"]*\"\s+)?fn\s+(\w+)"
)
IMPL = re.compile(r"^impl\b(?:<[^>]*>)?\s+(?:[\w:<>, ]+\s+for\s+)?([A-Za-z_]\w*)")
TEST_FILES = {"tests.rs", "conformance.rs", "robustness.rs"}


def read_lcov(path):
    """Return {abs source path: {line: hit count}}."""
    hits, current = {}, None
    with open(path, encoding="utf-8") as fh:
        for raw in fh:
            line = raw.strip()
            if line.startswith("SF:"):
                current = hits.setdefault(os.path.realpath(line[3:]), {})
            elif line.startswith("DA:") and current is not None:
                num, count = line[3:].split(",")[:2]
                current[int(num)] = current.get(int(num), 0) + int(count)
            elif line == "end_of_record":
                current = None
    return hits


def strip_literals(text):
    """Drop string/char literals and // comments so braces inside them don't count."""
    text = re.sub(r'"(?:\\.|[^"\\])*"', '""', text)
    text = re.sub(r"'(?:\\.|[^'\\])'", "''", text)
    return text.split("//", 1)[0]


def body_end(lines, start):
    """Index of the line closing the fn that starts at `start`, or None (no body)."""
    depth, opened = 0, False
    for i in range(start, len(lines)):
        code = strip_literals(lines[i])
        if not opened and ";" in code and "{" not in code:
            return None  # trait method declaration without a body
        for ch in code:
            if ch == "{":
                depth, opened = depth + 1, True
            elif ch == "}":
                depth -= 1
                if opened and depth == 0:
                    return i
    return None


def public_fns(src_dir):
    for name in sorted(os.listdir(src_dir)):
        if not name.endswith(".rs") or name in TEST_FILES:
            continue
        path = os.path.realpath(os.path.join(src_dir, name))
        with open(path, encoding="utf-8") as fh:
            lines = fh.read().splitlines()
        owner, test_only = None, False
        for i, line in enumerate(lines):
            m = IMPL.match(line)
            if m:
                owner = m.group(1)
            elif line.startswith("}"):
                owner = None
            if line.lstrip().startswith("#[cfg(test)]"):
                nxt = lines[i + 1].lstrip() if i + 1 < len(lines) else ""
                if nxt.startswith("mod "):
                    break  # in-file test modules sit at the end of each file
                test_only = True  # the next item is a test-only helper
                continue
            if test_only and re.search(r"\bfn\s", line):
                test_only = False
                continue
            m = PUB_FN.match(line)
            if not m:
                continue
            end = body_end(lines, i)
            if end is None:
                continue
            fn = f"{owner}::{m.group(1)}" if owner else m.group(1)
            yield path, name, fn, i + 1, end + 1


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    lcov = read_lcov(sys.argv[1])
    src_dir = sys.argv[2] if len(sys.argv) > 2 else "ocp/src"
    top = int(sys.argv[3]) if len(sys.argv) > 3 else 10

    rows = []
    for path, name, fn, first, last in public_fns(src_dir):
        da = lcov.get(path, {})
        instrumented = [n for n in range(first, last + 1) if n in da]
        if not instrumented:
            continue
        missed = sum(1 for n in instrumented if da[n] == 0)
        pct = 100.0 * (len(instrumented) - missed) / len(instrumented)
        rows.append((pct, -missed, name, first, fn, len(instrumented), missed))
    if not rows:
        sys.exit(f"no {src_dir} public functions matched the lcov report {sys.argv[1]}")
    rows.sort()

    total = len(rows)
    untested = sum(1 for r in rows if r[0] == 0.0)
    print(f"### OCP coverage: {top} least-covered public functions\n")
    print(f"{total} public functions with instrumented lines; {untested} never executed by `cargo test -p oceanmail-ocp --lib`.\n")
    print("| # | Function | Location | Lines covered | Missed |")
    print("| --- | --- | --- | --- | --- |")
    for idx, (pct, _, name, first, fn, inst, missed) in enumerate(rows[:top], 1):
        print(f"| {idx} | `{fn}` | `ocp/src/{name}:{first}` | {pct:.0f}% of {inst} | {missed} |")
    print("\nInformational, not a required check. Line counts come from the lcov report in the job artifact.")


if __name__ == "__main__":
    main()
