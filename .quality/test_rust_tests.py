"""Negative base/head probes for the authoritative Rust test inventory (station #6).

Fixture crates have no dependencies, so `--locked` builds run offline. rstest,
test_case and parameterized Tokio attributes are not in their lockfile; those
macros expand to ordinary libtest tests, which the macro_rules probe stands in
for. The real Station run covers plain and parameterized `#[tokio::test]`.
"""

from pathlib import Path
import shutil
import tempfile
import unittest

from config_guard import verify
from diagnostics import ReportError
from execution_policy import environment
from git_state import GitState
from rust_tests import Identity, inventory
from test_git_state import git, initialize

MANIFEST = '[package]\nname = "fixture"\nversion = "0.1.0"\nedition = "2021"\n'
LOCK = 'version = 4\n\n[[package]]\nname = "fixture"\nversion = "0.1.0"\n'
LIB = """macro_rules! generated {
    ($($name:ident),*) => { $(#[test] fn $name() {})* };
}
generated!(made_a, made_b);

mod first {
    #[test]
    fn same() {}
}

mod second {
    #[test]
    fn same() {}
}

#[test]
#[should_panic(expected = "]")]
fn bracket_argument() {
    panic!("]")
}

#[test]
fn real() {}
"""


def crate(root: Path) -> str:
    _ = initialize(root)
    (root / '.quality').mkdir()
    _ = (root / '.quality/suppressions.json').write_text('{"entries": []}\n')
    _ = (root / 'Cargo.toml').write_text(MANIFEST)
    _ = (root / 'Cargo.lock').write_text(LOCK)
    _ = (root / '.gitignore').write_text('/target\n')
    (root / 'src').mkdir()
    _ = (root / 'src/lib.rs').write_text(LIB)
    _ = git(root, 'add', '.')
    _ = git(root, 'commit', '-qm', 'crate')
    return git(root, 'rev-parse', 'HEAD')


def propose(root: Path, files: dict[str, str]) -> None:
    for name, text in files.items():
        (root / name).parent.mkdir(parents=True, exist_ok=True)
        _ = (root / name).write_text(text)
    _ = git(root, 'add', '-A')
    _ = git(root, 'commit', '-qm', 'proposal')


@unittest.skipUnless(shutil.which('cargo'), 'needs cargo with Rust 1.98.1')
class RustInventory(unittest.TestCase):
    def check(
        self,
        files: dict[str, str],
        message: str | None,
        before: dict[str, str] | None = None,
    ) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / 'repo'
            root.mkdir()
            base = crate(root)
            if before:
                propose(root, before)
                base = git(root, 'rev-parse', 'HEAD')
            propose(root, files)
            state = GitState(root, base)
            work = Path(directory) / 'work'
            if message is None:
                verify(state, work)
            else:
                with self.assertRaisesRegex(ReportError, message):
                    verify(state, work)

    def test_compiled_identities_are_module_qualified(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / 'repo'
            root.mkdir()
            _ = crate(root)
            work = Path(directory) / 'work'
            found = inventory(root, work / 'target', environment(work)).tests
            self.assertEqual(
                {item.name for item in found},
                {
                    'made_a',
                    'made_b',
                    'first::same',
                    'second::same',
                    'bracket_argument',
                    'real',
                },
            )
            self.assertIn(Identity('fixture', 'lib', 'fixture', 'second::same'), found)

    def test_unchanged_tests_and_new_code_pass(self) -> None:
        self.check({'src/lib.rs': LIB + '\npub fn added() {}\n'}, None)

    def test_ignored_test_stays_in_inventory(self) -> None:
        # The ignore directive itself is the native-policy guard's job.
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / 'repo'
            root.mkdir()
            _ = crate(root)
            _ = (root / 'src/lib.rs').write_text(
                LIB.replace('#[test]\nfn real', '#[test]\n#[ignore]\nfn real')
            )
            work = Path(directory) / 'work'
            names = {
                i.name
                for i in inventory(root, work / 'target', environment(work)).tests
            }
            self.assertIn('real', names)

    def test_removed_tests_fail(self) -> None:
        for label, source in (
            ('macro-generated', LIB.replace('made_a, made_b', 'made_a')),
            (
                'duplicate short name',
                LIB.replace(
                    'mod second {\n    #[test]\n    fn same() {}\n}', 'mod second {}'
                ),
            ),
            (
                'attribute argument',
                LIB.replace('#[test]\n#[should_panic', '#[should_panic'),
            ),
            (
                'block-comment decoy',
                LIB.replace('#[test]\nfn real() {}', '/* #[test]\nfn real() {} */'),
            ),
            (
                'doc decoy',
                LIB.replace(
                    '#[test]\nfn real() {}',
                    '/// #[test]\n/// fn real() {}\npub fn other() {}',
                ),
            ),
            (
                'string decoy',
                LIB.replace(
                    '#[test]\nfn real() {}',
                    'pub const S: &str = "#[test] fn real() {}";',
                ),
            ),
            (
                'cfg removal',
                LIB.replace('#[test]\nfn real', '#[cfg(any())]\n#[test]\nfn real'),
            ),
        ):
            with self.subTest(label):
                self.check({'src/lib.rs': source}, 'test identities removed/renamed')

    def test_moving_a_test_to_another_target_fails(self) -> None:
        self.check(
            {
                'src/lib.rs': LIB.replace('#[test]\nfn real() {}', ''),
                'tests/moved.rs': '#[test]\nfn real() {}\n',
            },
            'test identities removed/renamed',
        )

    def test_orphaned_module_fails(self) -> None:
        self.check(
            {'src/orphan.rs': '#[test]\nfn hidden() {}\n'},
            'compiled into no measured target',
        )

    def test_test_attribute_outside_workspace_fails(self) -> None:
        # A nested crate that is not a workspace member, like ocp/fuzz.
        fuzz = {'fuzz/Cargo.toml': MANIFEST.replace('fixture', 'fuzz')}
        self.check(
            {'fuzz/src/lib.rs': '#[test]\nfn hidden() {}\n'},
            'outside the measured workspace',
            fuzz,
        )
        self.check({'fuzz/src/lib.rs': 'pub fn seed() {}\n'}, None, fuzz)

    def test_features_need_a_reviewed_matrix(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / 'repo'
            root.mkdir()
            _ = crate(root)
            _ = (root / 'Cargo.toml').write_text(
                MANIFEST + '\n[features]\nextra = []\n'
            )
            work = Path(directory) / 'work'
            with self.assertRaisesRegex(ReportError, 'Cargo features'):
                _ = inventory(root, work / 'target', environment(work))

    def test_custom_harness_needs_a_reviewed_policy(self) -> None:
        # Its binary is its own main: listing it would run it, and empty
        # output would read as a measured target with no tests.
        for table in (
            '[lib]\nharness = false\n',
            '[[test]]\nname = "custom"\npath = "tests/custom.rs"\nharness = false\n',
        ):
            with self.subTest(table), tempfile.TemporaryDirectory() as directory:
                root = Path(directory) / 'repo'
                root.mkdir()
                _ = crate(root)
                (root / 'tests').mkdir()
                _ = (root / 'tests/custom.rs').write_text('fn main() {}\n')
                _ = (root / 'Cargo.toml').write_text(MANIFEST + '\n' + table)
                work = Path(directory) / 'work'
                with self.assertRaisesRegex(ReportError, 'harness = false'):
                    _ = inventory(root, work / 'target', environment(work))

    def test_compile_failure_is_not_an_empty_inventory(self) -> None:
        self.check(
            {'src/lib.rs': LIB + '\nfn broken( {}\n'}, 'inventory command failed'
        )


if __name__ == '__main__':
    unittest.main()
