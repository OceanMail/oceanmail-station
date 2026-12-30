#!/usr/bin/env python3
"""Fail unless every direct dependency is declared at an exact version.

ADR-028 rule 2 (station #811): each direct dependency, dev- and build-
dependencies included, is `=x.y.z`. Path dependencies are exempt. Reads
`cargo metadata --no-deps` for each manifest given (default: the root
workspace and ocp/fuzz, which is its own workspace), so it needs no
network and does not touch Cargo.lock.

Usage: check-exact-deps.py [MANIFEST ...]
"""
import json
import re
import subprocess
import sys

EXACT = re.compile(r"^=\d+\.\d+\.\d+([-+][0-9A-Za-z.+-]*)?$")


def offenders(manifest):
    out = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1", "--manifest-path", manifest],
        capture_output=True, text=True, check=True).stdout
    bad = []
    for pkg in json.loads(out)["packages"]:
        for dep in pkg["dependencies"]:
            if dep.get("path") is not None:
                continue
            if not EXACT.match(dep["req"]):
                kind = dep["kind"] or "normal"
                bad.append("%s: %s dependency %s is %r, not =x.y.z"
                           % (pkg["manifest_path"], kind, dep["name"], dep["req"]))
    return bad


def main(argv):
    manifests = argv or ["Cargo.toml", "ocp/fuzz/Cargo.toml"]
    bad = [b for m in manifests for b in offenders(m)]
    for b in bad:
        print("::error::" + b)
    if bad:
        print("%d direct dependenc%s without an exact version (ADR-028 rule 2)"
              % (len(bad), "y" if len(bad) == 1 else "ies"))
        return 1
    print("every direct dependency is an exact version (%s)" % ", ".join(manifests))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
