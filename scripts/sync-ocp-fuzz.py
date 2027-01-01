#!/usr/bin/env python3
"""Keep ocp/fuzz in step with ocp after a root dependency update.

ocp/fuzz is its own workspace with its own Cargo.lock (station #687), and
it depends on oceanmail-ocp by path. A root Dependabot PR changes
ocp/Cargo.toml but not ocp/fuzz, so two things go stale (station #885):

- a crate that both ocp and ocp/fuzz pin directly (tokio) keeps the old
  exact pin in ocp/fuzz/Cargo.toml, and two exact pins of one semver-
  compatible crate cannot both resolve;
- ocp/fuzz/Cargo.lock still records ocp's old dependency versions, so the
  `--locked` checks in rust-quality.yml and ocp-fuzz.yml fail.

With no argument, this script moves each shared pin in ocp/fuzz/Cargo.toml
to ocp's version and lets cargo update ocp/fuzz/Cargo.lock as little as it
must (cargo keeps every locked version that still fits). It needs the
crates.io index. Commit both files and push them to the PR branch.

With --check (CI), it changes nothing and fails with a pointer to this
script when a shared pin differs or ocp/fuzz/Cargo.lock does not match.

Usage: sync-ocp-fuzz.py [--check]
"""
import json
import re
import subprocess
import sys

OCP = "ocp/Cargo.toml"
FUZZ = "ocp/fuzz/Cargo.toml"
HINT = "run scripts/sync-ocp-fuzz.py and commit ocp/fuzz/Cargo.toml and ocp/fuzz/Cargo.lock"


def direct_deps(manifest, package):
    """Map name -> exact req for the package's non-path dependencies."""
    out = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1", "--manifest-path", manifest],
        capture_output=True, text=True, check=True).stdout
    deps = {}
    for pkg in json.loads(out)["packages"]:
        if pkg["name"] != package:
            continue
        for dep in pkg["dependencies"]:
            if dep.get("path") is None:
                deps.setdefault(dep["name"], set()).add(dep["req"])
    return deps


def mismatches():
    ocp = direct_deps(OCP, "oceanmail-ocp")
    fuzz = direct_deps(FUZZ, "oceanmail-ocp-fuzz")
    found = []
    for name in sorted(set(ocp) & set(fuzz)):
        if len(ocp[name]) != 1:
            # ocp pins it at two versions (normal and dev): leave it to a person.
            raise SystemExit("::error::%s pins %s at %s; expected one version"
                             % (OCP, name, ", ".join(sorted(ocp[name]))))
        want = next(iter(ocp[name]))
        for have in sorted(fuzz[name]):
            if have != want:
                found.append((name, have, want))
    return found


def rewrite(found):
    with open(FUZZ, encoding="utf-8") as f:
        text = f.read()
    for name, have, want in found:
        # `name = "=x"` or `name = { version = "=x", ... }` on one line.
        pattern = re.compile(
            r'^(%s\s*=\s*(?:\{[^\n]*?\bversion\s*=\s*)?")%s(")' % (re.escape(name), re.escape(have)),
            re.MULTILINE)
        text, n = pattern.subn(lambda m: m.group(1) + want + m.group(2), text)
        if n == 0:
            raise SystemExit("::error::could not find the %s pin %s in %s" % (name, have, FUZZ))
        print("%s: %s %s -> %s" % (FUZZ, name, have, want))
    with open(FUZZ, "w", encoding="utf-8") as f:
        f.write(text)


def cargo_metadata(locked):
    cmd = ["cargo", "metadata", "--format-version", "1", "--manifest-path", FUZZ]
    if locked:
        cmd.append("--locked")
    return subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)


def main(argv):
    if argv not in ([], ["--check"]):
        print(__doc__)
        return 2
    found = mismatches()
    if argv == ["--check"]:
        for name, have, want in found:
            print("::error::%s pins %s at %s, but %s pins it at %s; %s"
                  % (FUZZ, name, have, OCP, want, HINT))
        if found:
            return 1
        res = cargo_metadata(locked=True)
        if res.returncode != 0:
            print(res.stderr, end="")
            print("::error::ocp/fuzz/Cargo.lock does not match its manifests; " + HINT)
            return 1
        print("ocp/fuzz pins and Cargo.lock match ocp")
        return 0
    if found:
        rewrite(found)
    res = cargo_metadata(locked=False)
    if res.returncode != 0:
        print(res.stderr, end="")
        return 1
    print("ocp/fuzz is in step with ocp; review and commit ocp/fuzz/Cargo.toml and Cargo.lock")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
