"""Authoritative Rust test identities for the test-deletion guard (station #6).

Source matching cannot see what rustc compiles: parameterized attributes,
macro-generated tests and same-named tests in different modules escape it,
and comments or strings can fake a test. This module builds the base and the
head tree with `cargo test --no-run` and asks each compiled libtest target for
its own list. A test's identity is (package, target kind, target, module path).

Scope is fail-closed. A build or listing that fails, or a listing in an unknown
format, is a setup failure, never an empty inventory. Every tracked `.rs` file
of a workspace member must be read by rustc for some target, so an orphaned
module cannot hold tests nobody measures. Cargo features and `harness = false`
targets fail until a reviewed matrix or policy exists. A `.rs` file outside the
workspace (for example a separate fuzz crate) is unmeasured: it fails if it
carries a test-like attribute. Doctests are not inventoried.

Building runs build scripts and proc macros, and listing runs each compiled test
binary with `--list`. This has the same trust as the build itself. The scanner
environment isolates configuration; it is not a sandbox (S3A-HANDOFF.md).
"""

from dataclasses import asdict, dataclass
import io
import json
from pathlib import Path, PurePosixPath
import re
import subprocess
import tarfile
import tomllib
from typing import cast

from diagnostics import ReportError, require
from execution_policy import environment, reject_external_cargo_config
from git_state import GitState

RUST = '1.98.1'
LISTING = re.compile(r'(.+): (test|benchmark)')
HASHED = re.compile(r'-([0-9a-f]{16})(?:\.\w+)?$')
TEST_LIKE = re.compile(r'#\s*!?\s*\[[^\]]*\b(?:test|test_case|rstest)\b')


@dataclass(frozen=True, order=True)
class Identity:
    package: str
    kind: str
    target: str
    name: str


@dataclass(frozen=True)
class Inventory:
    tests: frozenset[Identity]
    inputs: frozenset[str]  # tree-relative files rustc read for any artifact
    members: frozenset[str]  # tree-relative directories of member manifests


def run(argv: list[str], cwd: Path, env: dict[str, str], timeout: float) -> str:
    try:
        result = subprocess.run(
            argv,
            cwd=cwd,
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired, UnicodeError) as exc:
        raise ReportError('Rust test inventory command failed: ' + argv[0]) from exc
    require(
        result.returncode == 0,
        'Rust test inventory command failed: '
        + ' '.join(argv[:3])
        + '\n'
        + result.stderr[-2000:],
    )
    return result.stdout


def export(state: GitState, revision: str, dest: Path) -> None:
    require(revision in (state.base, state.head), 'untrusted revision selection')
    try:
        archive = subprocess.run(
            ['git', '--no-replace-objects', '-C', str(state.root), 'archive', revision],
            capture_output=True,
            timeout=120,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        raise ReportError('cannot export Rust inventory tree') from exc
    require(archive.returncode == 0, 'cannot export Rust inventory tree')
    dest.mkdir(parents=True)
    with tarfile.open(fileobj=io.BytesIO(archive.stdout)) as tar:
        tar.extractall(dest, filter='data')


def dep_inputs(artifacts: list[list[str]], tree: Path) -> set[str]:
    """Tree-relative files named in the dep-info of this build's own artifacts.

    rustc writes `<stem>-<hash>.d` next to each artifact, with one `path:` rule
    line per input. Workspace paths are relative to the workspace root; any
    absolute path under the tree is made relative. Only this build's own
    artifacts are read, not stale files left in the target directory.
    """
    root = str(tree.resolve()) + '/'
    found: set[str] = set()
    for group in artifacts:
        hashes = {m.group(1) for n in group if (m := HASHED.search(n)) is not None}
        if not hashes:
            # Only an uplifted copy (target/debug/<bin>), with no dep-info of
            # its own: a non-test build that integration tests need. Skipping it
            # can only add orphan failures, never hide a file.
            continue
        infos = {
            info
            for name in group
            for value in hashes
            for info in Path(name).parent.glob('*-' + value + '.d')
        }
        require(bool(infos), 'missing dep-info for ' + ', '.join(group))
        for info in infos:
            for line in info.read_text(errors='replace').splitlines():
                if line.startswith('#') or not line.endswith(':') or ': ' in line:
                    continue
                name = line[:-1].replace('\\ ', ' ')
                if name.startswith(root):
                    found.add(name[len(root) :])
                elif not name.startswith('/'):
                    found.add(PurePosixPath(name).as_posix())
    return found


def custom_harness(manifest: Path) -> bool:
    """Whether any target opts out of libtest. `cargo metadata` omits harness.

    Such a target's binary is its own `main`: listing it would run test code,
    and an empty output would read as a measured target with no tests.
    """
    try:
        data = tomllib.loads(manifest.read_text())
    except (OSError, UnicodeError, tomllib.TOMLDecodeError) as exc:
        raise ReportError('cannot read Cargo manifest: ' + str(manifest)) from exc
    targets: list[object] = [data.get('lib', {})]
    for table in ('bin', 'test', 'bench', 'example'):
        entries: object = data.get(table, [])
        if isinstance(entries, list):
            targets.extend(cast(list[object], entries))
        else:
            targets.append(entries)
    return any(
        isinstance(t, dict)
        and cast(dict[str, object], t).get('harness', True) is not True
        for t in targets
    )


def listing(executable: str, cwd: Path, env: dict[str, str]) -> set[str]:
    names: set[str] = set()
    for line in run(
        [executable, '--list', '--format', 'terse'], cwd, env, 300
    ).splitlines():
        if not line:
            continue
        match = LISTING.fullmatch(line)
        require(match is not None, 'unrecognized libtest listing: ' + line[:200])
        assert match is not None
        names.add(match.group(1))
    return names


def inventory(tree: Path, target_dir: Path, env: dict[str, str]) -> Inventory:
    reject_external_cargo_config(tree)
    cargo = ['cargo', '+' + RUST]
    metadata = json.loads(
        run(
            cargo + ['metadata', '--locked', '--no-deps', '--format-version', '1'],
            tree,
            env,
            600,
        )
    )
    workspace = set(metadata['workspace_members'])
    names: dict[str, str] = {}
    members: set[str] = set()
    for package in metadata['packages']:
        if package['id'] not in workspace:
            continue
        require(
            not package['features'],
            'Cargo features need a reviewed test-inventory matrix: ' + package['name'],
        )
        names[package['id']] = package['name']
        require(
            not custom_harness(Path(package['manifest_path'])),
            'harness = false needs a reviewed test-inventory policy: '
            + package['name'],
        )
        manifest = Path(package['manifest_path']).resolve().parent
        members.add(manifest.relative_to(tree.resolve()).as_posix())
    output = run(
        cargo
        + [
            'test',
            '--locked',
            '--workspace',
            '--all-targets',
            '--no-run',
            '--message-format=json',
            '--target-dir',
            str(target_dir),
        ],
        tree,
        env,
        3600,
    )
    tests: set[Identity] = set()
    artifacts: list[list[str]] = []
    for line in output.splitlines():
        message = json.loads(line)
        if (
            message.get('reason') != 'compiler-artifact'
            or message['package_id'] not in names
        ):
            continue
        artifacts.append(
            [n for n in message['filenames'] if not n.endswith(('.rmeta', '.d'))]
        )
        if not message['profile']['test']:
            continue
        require(message['executable'] is not None, 'test target without executable')
        target = message['target']
        for name in listing(message['executable'], tree, env):
            tests.add(
                Identity(
                    names[message['package_id']],
                    target['kind'][0],
                    target['name'],
                    name,
                )
            )
    return Inventory(
        frozenset(tests), frozenset(dep_inputs(artifacts, tree)), frozenset(members)
    )


def owner(filename: str, manifests: set[str]) -> str | None:
    """The directory of the nearest Cargo.toml above `filename`, if any."""
    for parent in PurePosixPath(filename).parents:
        directory = parent.as_posix()
        if directory in manifests:
            return directory
    return None


def compare(state: GitState, work: Path) -> None:
    """Fail unless every base test identity is compiled and listed at head."""
    head_files = state.tracked(state.head)
    rust = sorted(name for name in head_files if name.endswith('.rs'))
    if 'Cargo.toml' not in head_files:
        inputs: frozenset[str] = frozenset()
        members: frozenset[str] = frozenset()
        removed: list[Identity] = []
        base_count = head_count = 0
    else:
        env = environment(work)
        # One target directory per tree: Cargo's artifact names do not depend
        # on the workspace path, and git archive mtimes predate any build, so a
        # shared directory would reuse the base's test binaries for the head.
        for side, revision in (('base', state.base), ('head', state.head)):
            export(state, revision, work / side)
        before = inventory(work / 'base', work / 'base-target', env)
        after = inventory(work / 'head', work / 'head-target', env)
        inputs, members = after.inputs, after.members
        removed = sorted(before.tests - after.tests)
        base_count, head_count = len(before.tests), len(after.tests)
    manifests = {
        PurePosixPath(name).parent.as_posix()
        for name in head_files
        if PurePosixPath(name).name == 'Cargo.toml'
    }
    orphaned: list[str] = []
    unmeasured: list[str] = []
    for filename in rust:
        if owner(filename, manifests) in members:
            if filename not in inputs:
                orphaned.append(filename)
        elif TEST_LIKE.search(state.read(state.head, filename)):
            unmeasured.append(filename)
    work.mkdir(parents=True, exist_ok=True)
    _ = (work / 'rust-tests.json').write_text(
        json.dumps(
            {
                'base_tests': base_count,
                'head_tests': head_count,
                'removed': [asdict(item) for item in removed],
                'orphaned': orphaned,
                'unmeasured': unmeasured,
            },
            indent=2,
        )
        + '\n'
    )
    require(
        not removed,
        'test identities removed/renamed: '
        + ', '.join(f'{i.package}/{i.kind}/{i.target}::{i.name}' for i in removed[:10]),
    )
    require(
        not orphaned,
        'Rust source compiled into no measured target: ' + ', '.join(orphaned[:10]),
    )
    require(
        not unmeasured,
        'test-like attribute outside the measured workspace: '
        + ', '.join(unmeasured[:10]),
    )
