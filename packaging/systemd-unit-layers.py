#!/usr/bin/env python3
"""Station #867: what systemd would start a unit with, from its files alone.

Reads a unit file and its drop-ins the way systemd layers them, and prints,
as bash assignments, the [Service] settings that decide how the service
starts:

    EXEC_START='...'          the one ExecStart= left after every reset
    ENV_ASSIGN=('K=V' ...)    Environment= assignments, in order
    ENV_FILES=('...' ...)     EnvironmentFile= entries, in order ('-' kept)

The smoke test (ci-install-smoke.sh) runs in a container without systemd as
PID 1, so it can't ask systemd; this reads the same files instead.

Layering (systemd.unit(5), "Drop-in"): the drop-in directories are
NAME.service.d, then each dash-prefix of NAME ("oceanmail-.service.d"), then
"service.d", under each unit path. A .conf file name in a directory earlier
on the unit path (/etc before /run before /usr/local/lib before /usr/lib)
hides the same name later; the files left apply after the unit itself, in
file name order. An empty ExecStart=, Environment= or EnvironmentFile=
clears what came before.

Usage: systemd-unit-layers.py [--root DIR] UNIT_NAME
"""

import shlex
import sys
from pathlib import Path

UNIT_PATH = (
    "etc/systemd/system",
    "run/systemd/system",
    "usr/local/lib/systemd/system",
    "usr/lib/systemd/system",
    "lib/systemd/system",
)


def dropin_dirs(name):
    """Drop-in directory names for `name`, most specific first."""
    stem, _, kind = name.rpartition(".")
    dirs = [f"{name}.d"]
    parts = stem.split("-")
    for i in range(len(parts) - 1, 0, -1):
        dirs.append("-".join(parts[:i]) + f"-.{kind}.d")
    dirs.append(f"{kind}.d")
    return dirs


def find_unit(root, name):
    for p in UNIT_PATH:
        f = root / p / name
        if f.is_file():
            return f
    sys.exit(f"{name}: not found on the unit path under {root}")


def dropins(root, name):
    """The drop-in files that apply, in the order systemd applies them."""
    chosen = {}
    # Most specific directory name first, then unit path order: the first
    # file with a given name wins.
    for d in dropin_dirs(name):
        for p in UNIT_PATH:
            dir_ = root / p / d
            if not dir_.is_dir():
                continue
            for f in sorted(dir_.glob("*.conf")):
                chosen.setdefault(f.name, f)
    return [chosen[k] for k in sorted(chosen)]


def service_settings(path):
    """(key, value) pairs of the [Service] section, continuations joined."""
    out, section, held = [], None, ""
    for raw in path.read_text().splitlines():
        line = held + raw.strip()
        held = ""
        if not line or line[0] in "#;":
            continue
        if line.endswith("\\"):
            held = line[:-1] + " "
            continue
        if line.startswith("[") and line.endswith("]"):
            section = line[1:-1]
            continue
        if section == "Service" and "=" in line:
            key, _, value = line.partition("=")
            out.append((key.strip(), value.strip()))
    return out


def main(argv):
    root = Path("/")
    if len(argv) >= 2 and argv[0] == "--root":
        root, argv = Path(argv[1]), argv[2:]
    if len(argv) != 1:
        sys.exit(__doc__.strip().splitlines()[-1])
    name = argv[0]
    exec_start, env, files = [], [], []
    for f in [find_unit(root, name), *dropins(root, name)]:
        for key, value in service_settings(f):
            if key == "ExecStart":
                # A non-empty ExecStart= adds a command; systemd refuses
                # more than one for every Type= but oneshot.
                exec_start = exec_start + [value] if value else []
            elif key == "Environment":
                env = env + shlex.split(value) if value else []
            elif key == "EnvironmentFile":
                files = files + [value] if value else []
    if exec_start and len(exec_start) != 1:
        sys.exit(f"{name}: more than one ExecStart= after layering")
    print(f"EXEC_START={shlex.quote(exec_start[0] if exec_start else '')}")
    print("ENV_ASSIGN=(" + " ".join(shlex.quote(a) for a in env) + ")")
    print("ENV_FILES=(" + " ".join(shlex.quote(f) for f in files) + ")")


if __name__ == "__main__":
    main(sys.argv[1:])
