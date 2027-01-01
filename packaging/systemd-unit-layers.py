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

Layering (systemd.unit(5), "Drop-in"; src/shared/dropin.c): on each unit
path in turn (/etc, /run, /usr/local/lib, /usr/lib, /lib), the directories
NAME.service.d and then each dash prefix of NAME ("oceanmail-.service.d");
after all of those, "service.d" on each unit path. The path comes first, so
/etc/.../oceanmail-.service.d/x.conf hides /usr/lib/.../NAME.service.d/x.conf
(as systemd loads a unit by name; "systemd-analyze verify /path/to/unit"
puts that file's directory first on the unit path, so it can differ).
The first file of each name in that order is the one used (an empty file or
a link to /dev/null hides the rest); the files left apply after the unit
itself, in file name order. An empty ExecStart=, Environment= or
EnvironmentFile= clears what came before.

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
    # As unit_file_find_dropin_dirs() does: the unit's own names on each
    # path in turn, then the type-level "service.d" on each path. The first
    # file with a given name wins.
    names = dropin_dirs(name)
    order = [(p, d) for p in UNIT_PATH for d in names[:-1]]
    order += [(p, names[-1]) for p in UNIT_PATH]
    for p, d in order:
        dir_ = root / p / d
        if not dir_.is_dir():
            continue
        for f in sorted(dir_.glob("*.conf")):
            chosen.setdefault(f.name, f)
    return [chosen[k] for k in sorted(chosen)]


def service_settings(path):
    """(key, value) pairs of the [Service] section, continuations joined."""
    out, section, held = [], None, ""
    # A continuation on the last line still ends there, as in systemd's
    # parser: the extra empty line closes it.
    for raw in [*path.read_text().splitlines(), ""]:
        # Inside a continuation systemd skips comment lines and keeps
        # joining (config_parse() in src/shared/conf-parser.c).
        if held and raw.strip()[:1] in ("#", ";"):
            continue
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
