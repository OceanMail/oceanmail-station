// SPDX-License-Identifier: AGPL-3.0-only
//! Unit tests for the pure shell helpers of `oceanmail-station-doctor`
//! (station #711): `state_db()` and `enqueue_limit()`. Each helper is cut
//! from the script itself, so the test cannot drift from a copy, and run
//! with `/bin/sh` on a temporary defaults file. No root, no network, no
//! packaged install.

use std::path::{Path, PathBuf};
use std::process::Command;

const DOCTOR: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/packaging/debian/mail/oceanmail-station-doctor"
);
const SH: &str = "/bin/sh";

/// The definition of shell function `name` in the doctor: from its
/// `name() {` line to the first line that is just `}`.
fn function(name: &str) -> String {
    let script = std::fs::read_to_string(DOCTOR).expect("read the doctor script");
    let head = format!("{name}() {{");
    let mut lines = script.lines().skip_while(|l| !l.starts_with(&head));
    let first = lines
        .next()
        .unwrap_or_else(|| panic!("{name}() is not in {DOCTOR}"));
    let mut body = vec![first];
    for line in lines {
        body.push(line);
        if line == "}" {
            return body.join("\n") + "\n";
        }
    }
    panic!("{name}() in {DOCTOR} has no closing line");
}

/// `false` (and a note) when there is no `/bin/sh` to run the helpers.
fn have_sh() -> bool {
    let ok = Path::new(SH).exists();
    if !ok {
        eprintln!("skipping the doctor's shell helper tests: {SH} not found");
    }
    ok
}

/// A defaults file holding `text`, in a directory of its own.
fn defaults(test: &str, text: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "oceanmail-doctor-shell-{test}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("oceanmail-ocp");
    std::fs::write(&path, text).unwrap();
    path
}

/// Run helper `name` with `args`: its stdout and exit status.
fn run(name: &str, args: &[&str]) -> (String, i32) {
    let script = format!("{}{name} \"$@\"\n", function(name));
    let out = Command::new(SH)
        .arg("-c")
        .arg(&script)
        .arg(SH)
        .args(args)
        .output()
        .expect("run /bin/sh");
    (
        String::from_utf8(out.stdout).unwrap(),
        out.status.code().expect("exit status"),
    )
}

fn state_db(test: &str, text: &str) -> (String, i32) {
    let path = defaults(test, text);
    let got = run("state_db", &[path.to_str().unwrap()]);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
    got
}

#[test]
fn state_db_reads_ocp_opts_as_the_unit_gets_it() {
    if !have_sh() {
        return;
    }
    let cases: &[(&str, &str, &str)] = &[
        (
            "unquoted",
            "OCP_OPTS=--state-db /var/lib/x.db --poll-s 5\n",
            "/var/lib/x.db",
        ),
        (
            "double",
            "OCP_OPTS=\"--state-db /var/lib/x.db --poll-s 5\"\n",
            "/var/lib/x.db",
        ),
        (
            "single",
            "OCP_OPTS='--state-db /var/lib/x.db --poll-s 5'\n",
            "/var/lib/x.db",
        ),
        (
            "inner",
            "OCP_OPTS='--state-db \"/var/lib/a b/s.db\" --poll-s 5'\n",
            "/var/lib/a b/s.db",
        ),
        (
            "last-flag",
            "OCP_OPTS=\"--state-db /a.db --state-db /b.db\"\n",
            "/b.db",
        ),
        (
            "last-line",
            "OCP_OPTS=\"--state-db /a.db\"\n# a comment\nOCP_OPTS=\"--state-db /b.db\"\n",
            "/b.db",
        ),
        ("indented", "  OCP_OPTS=\"--state-db /a.db\"  \n", "/a.db"),
        ("none", "OCP_OPTS=\"--poll-s 5\"\n", ""),
        ("empty", "OCP_OPTS=\n", ""),
        ("no-line", "OCP_TNC_PORT=8300\n", ""),
    ];
    for (name, text, want) in cases {
        assert_eq!(
            state_db(&format!("state-db-{name}"), text),
            (want.to_string(), 0),
            "{name}: {text:?}"
        );
    }
}

/// Station #702, #705: an unbalanced quote can't be split, and the helper
/// says so with rc 2 instead of reading as "no --state-db".
#[test]
fn state_db_refuses_an_unbalanced_quote() {
    if !have_sh() {
        return;
    }
    for (name, text) in [
        ("dq", "OCP_OPTS='--state-db \"/var/lib/x.db --poll-s 5'\n"),
        ("sq", "OCP_OPTS=\"--state-db '/var/lib/x.db\"\n"),
    ] {
        let (out, rc) = state_db(&format!("state-db-unbalanced-{name}"), text);
        assert_eq!(rc, 2, "{name}: {text:?} gave {out:?}");
    }
}

#[test]
fn state_db_without_a_defaults_file_is_off() {
    if !have_sh() {
        return;
    }
    let missing = std::env::temp_dir().join("oceanmail-doctor-shell-no-such-file");
    assert_eq!(
        run("state_db", &[missing.to_str().unwrap()]),
        (String::new(), 0)
    );
}

const MAX: &str = "OCP_ENQUEUE_MAX_ITEM_BYTES";
const WARN: &str = "OCP_ENQUEUE_WARN_ITEM_BYTES";

fn enqueue_limit(test: &str, text: &str, key: &str) -> String {
    let path = defaults(test, text);
    let (out, rc) = run("enqueue_limit", &[path.to_str().unwrap(), key]);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
    assert_eq!(rc, 0, "{test}: {text:?}");
    out.trim_end_matches('\n').to_string()
}

#[test]
fn enqueue_limit_reads_settings_as_enqueue_does() {
    if !have_sh() {
        return;
    }
    let cases: &[(&str, &str, &str)] = &[
        ("unset", "OCP_TNC_PORT=8300\n", "default"),
        ("empty", "OCP_ENQUEUE_MAX_ITEM_BYTES=\n", "default"),
        (
            "empty-quotes",
            "OCP_ENQUEUE_MAX_ITEM_BYTES=\"\"\n",
            "default",
        ),
        ("zero", "OCP_ENQUEUE_MAX_ITEM_BYTES=0\n", "none"),
        ("zeros", "OCP_ENQUEUE_MAX_ITEM_BYTES=000\n", "none"),
        (
            "number",
            "OCP_ENQUEUE_MAX_ITEM_BYTES=300000\n",
            "limit 300000",
        ),
        (
            "plus",
            "OCP_ENQUEUE_MAX_ITEM_BYTES=+300000\n",
            "limit 300000",
        ),
        (
            "leading-zero",
            "OCP_ENQUEUE_MAX_ITEM_BYTES=0070\n",
            "limit 70",
        ),
        (
            "double",
            "OCP_ENQUEUE_MAX_ITEM_BYTES=\"4096\"\n",
            "limit 4096",
        ),
        (
            "single",
            "OCP_ENQUEUE_MAX_ITEM_BYTES='4096'\n",
            "limit 4096",
        ),
        (
            "blanks",
            "  OCP_ENQUEUE_MAX_ITEM_BYTES = 4096 \r\n",
            "limit 4096",
        ),
        (
            "last-wins",
            "OCP_ENQUEUE_MAX_ITEM_BYTES=1\nOCP_ENQUEUE_MAX_ITEM_BYTES=2\n",
            "limit 2",
        ),
        (
            "comment",
            "OCP_ENQUEUE_MAX_ITEM_BYTES=1\n# OCP_ENQUEUE_MAX_ITEM_BYTES=2\n",
            "limit 1",
        ),
        (
            "u64-max",
            "OCP_ENQUEUE_MAX_ITEM_BYTES=18446744073709551615\n",
            "limit 18446744073709551615",
        ),
        (
            "u64-over",
            "OCP_ENQUEUE_MAX_ITEM_BYTES=18446744073709551616\n",
            "bad 1 18446744073709551616",
        ),
        (
            "too-long",
            "OCP_ENQUEUE_MAX_ITEM_BYTES=123456789012345678901\n",
            "bad 1 123456789012345678901",
        ),
        (
            "words",
            "# size\nOCP_ENQUEUE_MAX_ITEM_BYTES=64k\n",
            "bad 2 64k",
        ),
        ("sign-only", "OCP_ENQUEUE_MAX_ITEM_BYTES=+\n", "bad 1 +"),
        ("negative", "OCP_ENQUEUE_MAX_ITEM_BYTES=-1\n", "bad 1 -1"),
        (
            "unmatched-quote",
            "OCP_ENQUEUE_MAX_ITEM_BYTES=\"4096'\n",
            "bad 1 \"4096'",
        ),
        (
            "other-key",
            "OCP_ENQUEUE_MAX_ITEM_BYTES_X=5\nX_OCP_ENQUEUE_MAX_ITEM_BYTES=5\n",
            "default",
        ),
    ];
    for (name, text, want) in cases {
        assert_eq!(
            enqueue_limit(&format!("enqueue-{name}"), text, MAX),
            *want,
            "{name}: {text:?}"
        );
    }
}

/// The two keys are read apart: each one's own value, last line and
/// line number.
#[test]
fn enqueue_limit_reads_each_key_on_its_own() {
    if !have_sh() {
        return;
    }
    let text = "OCP_ENQUEUE_WARN_ITEM_BYTES=1000\n\
                OCP_ENQUEUE_MAX_ITEM_BYTES=2000\n\
                OCP_ENQUEUE_WARN_ITEM_BYTES=lots\n";
    assert_eq!(enqueue_limit("enqueue-max", text, MAX), "limit 2000");
    assert_eq!(enqueue_limit("enqueue-warn", text, WARN), "bad 3 lots");
}
