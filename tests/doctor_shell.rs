// SPDX-License-Identifier: AGPL-3.0-only
//! Unit tests for the pure shell helpers of `oceanmail-station-doctor`
//! (station #711): `state_db()`, `enqueue_limit()`, (station #733)
//! `state_check_report()`, (station #739, #762) `station_env()`,
//! `station_db()` and `db_mismatch()`, and (station #779)
//! `conf_mail_domain()`, `submission_departure_check()` and
//! `ocp_departure_line()`. Each helper is cut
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
        // Station #774: without a --state-db of its own, the link gets the
        // unit's OCP_STATE_DB_OPTS, the Station database.
        ("none", "OCP_OPTS=\"--poll-s 5\"\n", PACKAGED_DB),
        ("empty", "OCP_OPTS=\n", PACKAGED_DB),
        ("no-line", "OCP_TNC_PORT=8300\n", PACKAGED_DB),
        ("commented", "#OCP_STATE_DB_OPTS=\n", PACKAGED_DB),
        ("off", "OCP_STATE_DB_OPTS=\n", ""),
        (
            "off-quoted",
            "OCP_STATE_DB_OPTS=\"\"\nOCP_OPTS=\"--poll-s 5\"\n",
            "",
        ),
        (
            "off-then-opts",
            "OCP_STATE_DB_OPTS=\nOCP_OPTS=\"--state-db /a.db\"\n",
            "/a.db",
        ),
        (
            "own-default",
            "OCP_STATE_DB_OPTS=\"--state-db '/srv/a b.db'\"\n",
            "/srv/a b.db",
        ),
        (
            "opts-wins",
            "OCP_STATE_DB_OPTS=\"--state-db /srv/s.db\"\nOCP_OPTS=\"--state-db /a.db\"\n",
            "/a.db",
        ),
        (
            "last-db-line",
            "OCP_STATE_DB_OPTS=\nOCP_STATE_DB_OPTS=\"--state-db /b.db\"\n",
            "/b.db",
        ),
        // Codex P2 on #783: a final empty reset wins over an earlier value.
        (
            "reset-db-line",
            "OCP_STATE_DB_OPTS=\"--state-db /srv/old.db\"\nOCP_STATE_DB_OPTS=\n",
            "",
        ),
        (
            "reset-opts-line",
            "OCP_STATE_DB_OPTS=\nOCP_OPTS=\"--state-db /a.db\"\nOCP_OPTS=\n",
            "",
        ),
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
        (
            "db-opts",
            "OCP_STATE_DB_OPTS='--state-db \"/var/lib/x.db'\n",
        ),
    ] {
        let (out, rc) = state_db(&format!("state-db-unbalanced-{name}"), text);
        assert_eq!(rc, 2, "{name}: {text:?} gave {out:?}");
    }
}

/// The unit's default --state-db (station #774), the Station database.
const PACKAGED_DB: &str = "/var/lib/oceanmail-station/station.db";

#[test]
fn state_db_without_a_defaults_file_is_the_station_database() {
    if !have_sh() {
        return;
    }
    let missing = std::env::temp_dir().join("oceanmail-doctor-shell-no-such-file");
    assert_eq!(
        run("state_db", &[missing.to_str().unwrap()]),
        (PACKAGED_DB.to_string(), 0)
    );
}

/// Station #774: the unit and the doctor agree on the default. The unit's
/// OCP_STATE_DB_OPTS is the one `state_db` falls back to, it comes before
/// --peer-auth and $OCP_OPTS on the ExecStart= line (so a --state-db in
/// OCP_OPTS wins, and it can't lower the peer authentication), and the
/// path is the Station's own OCEANMAIL_STATE_DB.
#[test]
fn the_link_unit_passes_the_station_database_before_ocp_opts() {
    let unit = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/packaging/debian/units/oceanmail-ocp.service"
    ))
    .unwrap();
    let station = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/packaging/debian/units/oceanmail-station.service"
    ))
    .unwrap();
    assert!(
        unit.contains(&format!(
            "\nEnvironment=\"OCP_STATE_DB_OPTS=--state-db {PACKAGED_DB}\"\n"
        )),
        "{unit}"
    );
    assert!(
        station.contains(&format!("\nEnvironment=OCEANMAIL_STATE_DB={PACKAGED_DB}\n")),
        "{station}"
    );
    let exec = unit.lines().find(|l| l.starts_with("ExecStart=")).unwrap();
    // Before --peer-auth, so it can't lower it (the install smoke test,
    // #278, wants --peer-auth just before $OCP_OPTS).
    assert!(
        exec.ends_with(" $OCP_STATE_DB_OPTS --peer-auth ${OCP_PEER_AUTH} $OCP_OPTS"),
        "{exec}"
    );
    // The directory: the Station's StateDirectory, the same user, no wider.
    for line in [
        "User=oceanmail",
        "StateDirectory=oceanmail-station",
        "StateDirectoryMode=0750",
    ] {
        assert!(unit.lines().any(|l| l == line), "{line}");
        assert!(station.lines().any(|l| l == line), "{line}");
    }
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

/// Run the doctor's `state_check_report` on a check's exit status and
/// output, with `ok`, `bad` and `hint` printing what they get.
fn report(rc: i32, check: &str) -> String {
    let script = format!(
        "ok() {{ printf 'OK %s\\n' \"$*\"; }}\n\
         bad() {{ printf 'FAIL %s\\n' \"$*\"; }}\n\
         warn() {{ printf 'WARN %s\\n' \"$*\"; }}\n\
         hint() {{ printf '  %s\\n' \"$*\"; }}\n\
         OCP_DEFAULTS=/etc/default/oceanmail-ocp\n\
         {}state_check_report \"$@\"\n",
        function("state_check_report")
    );
    let out = Command::new(SH)
        .arg("-c")
        .arg(&script)
        .arg(SH)
        .args(["/s.db", &rc.to_string(), check])
        .output()
        .expect("run /bin/sh");
    String::from_utf8(out.stdout).unwrap()
}

/// Station #733: the doctor reports the scheduler line and the airtime
/// line of `state-check` apart; a refused ledger is a FAIL with a hint.
#[test]
fn state_check_report_shows_the_airtime_ledger() {
    if !have_sh() {
        return;
    }
    assert_eq!(
        report(
            0,
            "scheduler state readable: 2 peer(s) on record, 0 backing off\n\
             airtime: today placed 42s, answered 0s"
        ),
        "OK OCP link scheduler state readable: 2 peer(s) on record, 0 backing off (/s.db)\n\
         OK OCP link airtime: today placed 42s, answered 0s (/s.db)\n"
    );
    assert_eq!(
        report(
            0,
            "scheduler state readable: none stored yet\nairtime: none yet"
        ),
        "OK OCP link scheduler state readable: none stored yet (/s.db)\n\
         OK OCP link airtime: none yet (/s.db)\n"
    );
    assert_eq!(
        report(
            1,
            "scheduler state readable: none stored yet\n\
             airtime: refused (no placed_ms column)"
        ),
        "OK OCP link scheduler state readable: none stored yet (/s.db)\n\
         FAIL OCP link airtime ledger (ocp_airtime) in /s.db is refused: the link does not start\n\
         \x20 no placed_ms column\n\
         \x20 restore /s.db from a backup, or move the ocp_airtime table aside \
         (man 8 oceanmail-station-doctor)\n"
    );
    assert_eq!(
        report(
            0,
            "scheduler state readable: none stored yet\n\
             airtime: today unknown (Invalid column type Text)"
        ),
        "OK OCP link scheduler state readable: none stored yet (/s.db)\n\
         WARN OCP link airtime ledger in /s.db: today's totals do not read back; \
         the link still starts and meters\n\
         \x20 Invalid column type Text\n"
    );
    let both = report(
        1,
        "scheduler state refused: bad row\nairtime: refused (a view, not a table)",
    );
    assert_eq!(both.matches("FAIL ").count(), 2, "{both}");
    assert!(
        both.contains("  bad row; calls from peers are still answered\n"),
        "{both}"
    );
    // An airtime line the doctor doesn't know (an older binary gives none)
    // is not taken for OK.
    let old = report(0, "scheduler state readable: none stored yet");
    assert!(
        old.contains("FAIL cannot check the OCP link's airtime ledger in /s.db"),
        "{old}"
    );
    let gone = report(2, "cannot open /s.db: unable to open database file");
    assert!(
        gone.starts_with("FAIL OCP link cannot open its --state-db /s.db"),
        "{gone}"
    );
    assert_eq!(gone.matches("FAIL ").count(), 1, "{gone}");
}

/// Station #733: the real `state-check` on a foreign `ocp_airtime`, read
/// by the doctor's report.
#[test]
fn state_check_report_on_a_foreign_ledger() {
    if !have_sh() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("oceanmail-doctor-ledger-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("station.db");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch("CREATE TABLE ocp_airtime (day INTEGER PRIMARY KEY, placed_ms, answered_ms)")
        .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_oceanmail-ocp"))
        .args(["state-check", "--state-db"])
        .arg(&db)
        .output()
        .unwrap();
    let check = String::from_utf8(out.stdout).unwrap();
    let got = report(out.status.code().unwrap(), check.trim_end());
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        got.contains("FAIL OCP link airtime ledger (ocp_airtime) in /s.db is refused")
            && got.contains("  primary key is (day), not (utc_day)\n"),
        "{got}"
    );
}

/// Station #739: `db_mismatch` with an OCP and a Station settings file.
/// It needs `state_db` and `station_db`, cut from the script beside it.
fn db_mismatch(test: &str, ocp: &str, station: Option<&str>) -> (String, i32) {
    let ocp_path = defaults(test, ocp);
    let dir = ocp_path.parent().unwrap().to_path_buf();
    let station_path = dir.join("oceanmail-station");
    if let Some(text) = station {
        std::fs::write(&station_path, text).unwrap();
    }
    let script = format!(
        "{}{}{}{}db_mismatch \"$@\"\n",
        function("state_db"),
        function("station_env"),
        function("station_db"),
        function("db_mismatch")
    );
    // No systemctl, so the result is the same on a host with systemd.
    let out = Command::new(SH)
        .arg("-c")
        .arg(&script)
        .arg(SH)
        .arg(&ocp_path)
        .arg(&station_path)
        .env("PATH", tools(&dir, None))
        .output()
        .expect("run /bin/sh");
    let _ = std::fs::remove_dir_all(&dir);
    (
        String::from_utf8(out.stdout).unwrap(),
        out.status.code().expect("exit status"),
    )
}

#[test]
fn db_mismatch_warns_only_when_the_link_and_the_station_use_two_databases() {
    if !have_sh() {
        return;
    }
    let packaged = "/var/lib/oceanmail-station/station.db";
    let ocp = |db: &str| format!("OCP_OPTS=\"--state-db {db} --poll-s 60\"\n");
    // The same file: no line, with the unit's default or the Station's own
    // setting, however the path is spelt.
    for (name, link, station) in [
        ("same-default", packaged.to_string(), None),
        (
            "same-set",
            "/srv/s.db".to_string(),
            Some("OCEANMAIL_STATE_DB=/srv/s.db\n"),
        ),
        (
            "same-quoted",
            "/srv/s.db".to_string(),
            Some("OCEANMAIL_STATE_DB=\"/srv/s.db\"\n"),
        ),
        (
            "same-spelt",
            "/var/lib//oceanmail-station/./station.db".to_string(),
            None,
        ),
        (
            // systemd drops blanks after `=` (Codex P2 on #748).
            "same-blank",
            "/srv/s.db".to_string(),
            Some("OCEANMAIL_STATE_DB= /srv/s.db\n"),
        ),
        (
            "same-blank-quoted",
            "/srv/s.db".to_string(),
            Some("OCEANMAIL_STATE_DB=  \"/srv/s.db\"  \n"),
        ),
        (
            "same-last-line",
            "/srv/b.db".to_string(),
            Some("OCEANMAIL_STATE_DB=/srv/a.db\nOCEANMAIL_STATE_DB=/srv/b.db\n"),
        ),
    ] {
        assert_eq!(
            db_mismatch(&format!("dbm-{name}"), &ocp(&link), station),
            (String::new(), 0),
            "{name}"
        );
    }
    // Two files: both paths, the link's first.
    assert_eq!(
        db_mismatch("dbm-differ", &ocp("/srv/ocp.db"), None),
        (format!("/srv/ocp.db\n{packaged}\n"), 0)
    );
    assert_eq!(
        db_mismatch(
            "dbm-differ-set",
            &ocp(packaged),
            Some("OCEANMAIL_STATE_DB=/srv/s.db\n")
        ),
        (format!("{packaged}\n/srv/s.db\n"), 0)
    );
    // Station #774: the packaged default on both sides: nothing to say.
    assert_eq!(
        db_mismatch("dbm-unset", "OCP_OPTS=\"--poll-s 60\"\n", None),
        (String::new(), 0)
    );
    // The link on its default, the Station moved: both paths.
    assert_eq!(
        db_mismatch(
            "dbm-default-moved",
            "OCP_OPTS=\"--poll-s 60\"\n",
            Some("OCEANMAIL_STATE_DB=/srv/s.db\n")
        ),
        (format!("{packaged}\n/srv/s.db\n"), 0)
    );
    // Turned off: route admission and metering are off; nothing to say.
    assert_eq!(
        db_mismatch(
            "dbm-off",
            "OCP_STATE_DB_OPTS=\n",
            Some("OCEANMAIL_STATE_DB=/srv/s.db\n")
        ),
        (String::new(), 0)
    );
    // OCP_OPTS that can't be split: rc 2, as state_db (reported elsewhere).
    assert_eq!(
        db_mismatch("dbm-unbalanced", "OCP_OPTS='--state-db \"/a.db'\n", None).1,
        2
    );
}

/// A `bin` directory in `dir` for `PATH`: the tools the helpers use, linked
/// from the host, and with `systemctl` set, a stub `systemctl` that
/// answers `show -p LoadState --value UNIT` and `show -p Environment
/// --value UNIT` with `(load_state, environment)` for any unit and records
/// the unit it was asked about in `dir/unit` (station #762).
fn tools(dir: &Path, systemctl: Option<(&str, &str)>) -> PathBuf {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for tool in ["sed", "tail", "grep", "xargs", "printf", "awk", "realpath"] {
        let host = ["/usr/bin", "/bin"]
            .iter()
            .map(|d| Path::new(d).join(tool))
            .find(|p| p.exists())
            .unwrap_or_else(|| panic!("{tool} not found in /usr/bin or /bin"));
        std::os::unix::fs::symlink(host, bin.join(tool)).unwrap();
    }
    if let Some((load, env)) = systemctl {
        let stub = bin.join("systemctl");
        let quote = |v: &str| format!("'{}'", v.replace('\'', "'\\''"));
        std::fs::write(
            &stub,
            format!(
                "#!{SH}\n\
                 [ \"$1 $2 $4\" = \"show -p --value\" ] || exit 1\n\
                 printf '%s' \"$5\" > {unit}\n\
                 case \"$3\" in\n\
                 LoadState) printf '%s\\n' {load} ;;\n\
                 Environment) printf '%s\\n' {env} ;;\n\
                 *) exit 1 ;;\n\
                 esac\n",
                unit = quote(dir.join("unit").to_str().unwrap()),
                load = quote(load),
                env = quote(env),
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    bin
}

/// `station_db` on a settings file holding `file` (`None`: no file), with
/// `systemctl` as in [`tools`] (`None`: not installed). Its output and the
/// unit the stub was asked about, if any.
fn station_db(test: &str, file: Option<&str>, systemctl: Option<(&str, &str)>) -> (String, String) {
    let dir = std::env::temp_dir().join(format!(
        "oceanmail-doctor-shell-{test}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let settings = dir.join("oceanmail-station");
    if let Some(text) = file {
        std::fs::write(&settings, text).unwrap();
    }
    let script = format!(
        "{}{}station_db \"$@\"\n",
        function("station_env"),
        function("station_db")
    );
    let out = Command::new(SH)
        .arg("-c")
        .arg(&script)
        .arg(SH)
        .arg(&settings)
        .env("PATH", tools(&dir, systemctl))
        .output()
        .expect("run /bin/sh");
    assert!(out.status.success(), "{test}: {out:?}");
    let unit = std::fs::read_to_string(dir.join("unit")).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&dir);
    (String::from_utf8(out.stdout).unwrap(), unit)
}

/// Station #762: `station_db` takes the database the service really gets,
/// with a drop-in's `Environment=` read through `systemctl show`.
#[test]
fn station_db_reads_the_environment_systemd_gives_the_service() {
    if !have_sh() {
        return;
    }
    let packaged = "/var/lib/oceanmail-station/station.db";
    let unit_env = |db: &str| format!("OCEANMAIL_BIND=127.0.0.1:8080 OCEANMAIL_STATE_DB={db}");
    // A drop-in value and no file setting: the drop-in's value, asked of
    // the Station's unit.
    assert_eq!(
        station_db(
            "sdb-dropin",
            Some("OCEANMAIL_BIND=0.0.0.0:8080\n"),
            Some(("loaded", &unit_env("/srv/dropin.db")))
        ),
        ("/srv/dropin.db".into(), "oceanmail-station.service".into())
    );
    // No file at all: the same.
    assert_eq!(
        station_db(
            "sdb-dropin-nofile",
            None,
            Some(("loaded", &unit_env("/srv/dropin.db")))
        )
        .0,
        "/srv/dropin.db"
    );
    // Later assignments win (a drop-in after the unit's own line), and one
    // that systemctl quotes for its blank is one word, quotes removed.
    assert_eq!(
        station_db(
            "sdb-dropin-last",
            None,
            Some((
                "loaded",
                "OCEANMAIL_STATE_DB=/var/lib/oceanmail-station/station.db \
                 \"OCEANMAIL_STATE_DB=/srv/my db.db\""
            ))
        )
        .0,
        "/srv/my db.db"
    );
    // systemctl escapes `"`, `\`, `` ` `` and `$` with a backslash inside
    // the quotes (shell_maybe_quote): each comes back as the service gets
    // it (Codex P2 on #771).
    for (name, shown, value) in [
        (
            "sdb-esc-quote",
            r#""OCEANMAIL_STATE_DB=/srv/boat \"A\"/station.db""#,
            r#"/srv/boat "A"/station.db"#,
        ),
        (
            "sdb-esc-backslash",
            r#""OCEANMAIL_STATE_DB=/srv/a\\b.db""#,
            r"/srv/a\b.db",
        ),
        (
            "sdb-esc-dollar",
            r#"OCEANMAIL_BIND=127.0.0.1:8080 "OCEANMAIL_STATE_DB=/srv/\$x \`y\`.db""#,
            "/srv/$x `y`.db",
        ),
        (
            "sdb-esc-glob",
            r#""OCEANMAIL_STATE_DB=/srv/db*.db" OCEANMAIL_BIND=127.0.0.1:8080"#,
            "/srv/db*.db",
        ),
    ] {
        assert_eq!(
            station_db(name, None, Some(("loaded", shown))).0,
            value,
            "{name}"
        );
    }
    // A file setting wins over a drop-in, with the file's quote and blank
    // stripping (#748), and systemctl is not asked.
    assert_eq!(
        station_db(
            "sdb-file-wins",
            Some("OCEANMAIL_STATE_DB= \"/srv/file.db\" \n"),
            Some(("loaded", &unit_env("/srv/dropin.db")))
        ),
        ("/srv/file.db".into(), String::new())
    );
    // An empty file setting still overrides the drop-in: the unit's default.
    assert_eq!(
        station_db(
            "sdb-file-empty",
            Some("OCEANMAIL_STATE_DB=\n"),
            Some(("loaded", &unit_env("/srv/dropin.db")))
        )
        .0,
        packaged
    );
    // No systemctl: the #748 behaviour, the file's value or the default.
    assert_eq!(
        station_db("sdb-none", Some("OCEANMAIL_STATE_DB=/srv/file.db\n"), None).0,
        "/srv/file.db"
    );
    assert_eq!(station_db("sdb-none-unset", None, None).0, packaged);
    // An unknown unit: systemctl shows an empty Environment and not-found;
    // the default, not that empty environment.
    assert_eq!(
        station_db(
            "sdb-unknown",
            Some("OCEANMAIL_BIND=0.0.0.0:8080\n"),
            Some(("not-found", ""))
        ),
        (packaged.into(), "oceanmail-station.service".into())
    );
    // A loaded unit whose environment does not set it: the default.
    assert_eq!(
        station_db(
            "sdb-loaded-unset",
            None,
            Some(("loaded", "OCEANMAIL_BIND=127.0.0.1:8080"))
        )
        .0,
        packaged
    );
}

/// Station #779: run `call` after the doctor's functions `fns`, in a
/// directory of its own holding `files` (name, text), with `ok`, `warn`
/// and `hint` printing as the doctor does and `systemctl` as in [`tools`].
/// `DIR` in `files` and `call` is that directory. Its stdout and status.
fn shell_in(
    test: &str,
    fns: &[&str],
    files: &[(&str, &str)],
    call: &str,
    systemctl: Option<(&str, &str)>,
) -> (String, i32) {
    let dir = std::env::temp_dir().join(format!(
        "oceanmail-doctor-shell-{test}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let here = dir.to_str().unwrap();
    for (name, text) in files {
        std::fs::write(dir.join(name), text.replace("DIR", here)).unwrap();
    }
    let systemctl = systemctl.map(|(l, e)| (l.to_string(), e.replace("DIR", here)));
    let mut script = String::from(
        "QUIET=0\nOCP_DEFAULTS=/etc/default/oceanmail-ocp\n\
         ok() { [ \"$QUIET\" = 1 ] || printf 'OK    %s\\n' \"$*\"; }\n\
         warn() { printf 'WARN  %s\\n' \"$*\"; }\n\
         hint() { printf '      %s\\n' \"$*\"; }\n",
    );
    for f in fns {
        script += &function(f);
    }
    script += &call.replace("DIR", here);
    script += "\n";
    let out = Command::new(SH)
        .arg("-c")
        .arg(&script)
        .env(
            "PATH",
            tools(
                &dir,
                systemctl.as_ref().map(|(l, e)| (l.as_str(), e.as_str())),
            ),
        )
        .output()
        .expect("run /bin/sh");
    let _ = std::fs::remove_dir_all(&dir);
    (
        String::from_utf8(out.stdout).unwrap(),
        out.status.code().expect("exit status"),
    )
}

/// `station_env`: set (even to empty) or not, from the file or systemd.
#[test]
fn station_env_says_whether_a_setting_is_set() {
    if !have_sh() {
        return;
    }
    let env = |test, file: &str, systemctl| {
        shell_in(
            test,
            &["station_env"],
            &[("settings", file)],
            "v=\"$(station_env DIR/settings OCEANMAIL_STATION_CONF)\"; printf '%s rc=%s' \"$v\" $?",
            systemctl,
        )
        .0
    };
    assert_eq!(env("env-unset", "", None), " rc=1");
    assert_eq!(
        env("env-file", "OCEANMAIL_STATION_CONF= '/s.conf' \n", None),
        "/s.conf rc=0"
    );
    assert_eq!(env("env-empty", "OCEANMAIL_STATION_CONF=\n", None), " rc=0");
    // A name that only ends with it is another setting.
    assert_eq!(
        env("env-other", "X_OCEANMAIL_STATION_CONF=/x\n", None),
        " rc=1"
    );
    let shown = "OCEANMAIL_BIND=127.0.0.1:8080 \"OCEANMAIL_STATION_CONF=/a b.conf\"";
    assert_eq!(
        env("env-unit", "", Some(("loaded", shown))),
        "/a b.conf rc=0"
    );
    assert_eq!(
        env(
            "env-unit-unset",
            "",
            Some(("loaded", "OCEANMAIL_BIND=127.0.0.1:8080"))
        ),
        " rc=1"
    );
    assert_eq!(
        env("env-not-found", "", Some(("not-found", shown))),
        " rc=1"
    );
    // The file wins over the unit, as EnvironmentFile= does.
    assert_eq!(
        env(
            "env-file-wins",
            "OCEANMAIL_STATION_CONF=/f.conf\n",
            Some(("loaded", shown))
        ),
        "/f.conf rc=0"
    );
}

/// `conf_mail_domain` reads station.conf as `station_conf_mail_domain`
/// in src/submission.rs does (its unit test's cases).
#[test]
fn conf_mail_domain_reads_station_conf_as_the_service_does() {
    if !have_sh() {
        return;
    }
    let domain = |test: &str, text: &str| {
        shell_in(
            test,
            &["conf_mail_domain"],
            &[("station.conf", text)],
            "conf_mail_domain DIR/station.conf",
            None,
        )
        .0
    };
    assert_eq!(
        domain("md-plain", "grid_name=x\nmail_domain=B.Test\n"),
        "b.test\n"
    );
    assert_eq!(domain("md-quoted", "mail_domain=\"b.test.\""), "b.test\n");
    assert_eq!(
        domain("md-last", "mail_domain=a.test\nmail_domain=b.test"),
        "b.test\n"
    );
    assert_eq!(
        domain("md-blanks", "  mail_domain= b.test \r\n"),
        "b.test\n"
    );
    assert_eq!(domain("md-empty", "mail_domain=\n"), "");
    assert_eq!(domain("md-space", "mail_domain=b test"), "");
    assert_eq!(domain("md-none", "grid_name=x\n"), "");
    assert_eq!(
        domain("md-long", &format!("mail_domain={}\n", "a".repeat(254))),
        ""
    );
    // A later bad line wins over a good one, as in the service.
    assert_eq!(
        domain("md-last-bad", "mail_domain=a.test\nmail_domain=a_b\n"),
        ""
    );
    // No file: nothing, as when the service cannot read it.
    assert_eq!(
        shell_in(
            "md-missing",
            &["conf_mail_domain"],
            &[],
            "conf_mail_domain DIR/nope; printf 'rc=%s' $?",
            None
        )
        .0,
        "rc=0"
    );
}

/// AC 1 of #779: with the policy socket set, a WARN without a valid
/// mail domain and an OK naming it with one; nothing without the socket.
#[test]
fn submission_departure_check_warns_without_a_mail_domain() {
    if !have_sh() {
        return;
    }
    let check = |test: &str, settings: &str, conf: &str, systemctl| {
        shell_in(
            test,
            &[
                "station_env",
                "conf_mail_domain",
                "submission_departure_check",
            ],
            &[("settings", settings), ("station.conf", conf)],
            "submission_departure_check DIR/settings",
            systemctl,
        )
    };
    let socket = "OCEANMAIL_SUBMISSION_POLICY_SOCKET=/var/spool/postfix/oceanmail/policy\n";
    let with_conf = format!("{socket}OCEANMAIL_STATION_CONF=DIR/station.conf\n");
    let (got, rc) = check("sub-ok", &with_conf, "mail_domain=B.test\n", None);
    assert_eq!(rc, 0);
    assert!(
        got.starts_with(
            "OK    submission refuses recipients in b.test who have left this Station (/"
        ) && got.ends_with("/station.conf)\n"),
        "{got}"
    );
    let (got, _) = check("sub-warn", &with_conf, "grid_name=x\n", None);
    assert!(
        got.starts_with(
            "WARN  submission does not refuse recipients who have left this Station: \
             no valid mail_domain= in /"
        ) && got.contains(
            "      the Station's submission policy knows its accounts by mail_domain= in /"
        ),
        "{got}"
    );
    // No socket: the check is not in use; nothing to say.
    assert_eq!(
        check(
            "sub-off",
            "OCEANMAIL_STATION_CONF=DIR/station.conf\n",
            "",
            None
        ),
        (String::new(), 0)
    );
    assert_eq!(
        check(
            "sub-empty",
            "OCEANMAIL_SUBMISSION_POLICY_SOCKET=\n",
            "",
            None
        ),
        (String::new(), 0)
    );
    // Both settings from a drop-in, read through systemctl.
    let (got, _) = check(
        "sub-unit",
        "",
        "mail_domain=c.test\n",
        Some((
            "loaded",
            "OCEANMAIL_SUBMISSION_POLICY_SOCKET=/p OCEANMAIL_STATION_CONF=DIR/station.conf",
        )),
    );
    assert!(
        got.starts_with("OK    submission refuses recipients in c.test "),
        "{got}"
    );
    // Without OCEANMAIL_STATION_CONF the service reads the packaged path,
    // and the line names it.
    let (got, _) = check(
        "sub-default",
        socket,
        "",
        Some(("loaded", "OCEANMAIL_BIND=127.0.0.1:8080")),
    );
    assert!(got.contains(" /etc/oceanmail/station.conf"), "{got}");
}

/// AC 2 of #779: the OCP link without --state-db gets one informational
/// line (OK, so `--quiet` hides it); with one, nothing.
#[test]
fn ocp_departure_line_only_without_a_state_db() {
    if !have_sh() {
        return;
    }
    let line = |test: &str, call: &str| shell_in(test, &["ocp_departure_line"], &[], call, None).0;
    assert_eq!(
        line("ocp-dep-off", "ocp_departure_line ''"),
        "OK    OCP link has no --state-db: new mail for an account that has left this Station \
         is still handed over\n      remove the empty OCP_STATE_DB_OPTS= from \
         /etc/default/oceanmail-ocp (its default passes the Station database), or add \
         --state-db to OCP_OPTS, to hold it back\n"
    );
    assert_eq!(line("ocp-dep-on", "ocp_departure_line /srv/s.db"), "");
    assert_eq!(line("ocp-dep-quiet", "QUIET=1; ocp_departure_line ''"), "");
}
