// SPDX-License-Identifier: AGPL-3.0-only
//! One list of Station names, `tests/vectors/station_names.json`, for every
//! place that checks one: the Wharf client, `oceanmail-station-setup` and the
//! installer. The Server refuses what is on its `refused` side.

use oceanmail_station::station_name::station_name;
use std::path::Path;
use std::process::{Command, Output};

const ROOT: &str = env!("CARGO_MANIFEST_DIR");
const SETUP: &str = "packaging/debian/mail/oceanmail-station-setup";
const INSTALLER: &str = "packaging/installer/install.sh";

fn vectors() -> (Vec<(String, String)>, Vec<String>) {
    let text = include_str!("vectors/station_names.json");
    let v: serde_json::Value = serde_json::from_str(text).unwrap();
    (
        serde_json::from_value(v["accepted"].clone()).unwrap(),
        serde_json::from_value(v["refused"].clone()).unwrap(),
    )
}

fn have_sh() -> bool {
    let ok = Path::new("/bin/sh").exists();
    if !ok {
        eprintln!("skipping the shell checks: /bin/sh not found");
    }
    ok
}

fn setup_check(name: &str) -> Output {
    Command::new("/bin/sh")
        .arg(Path::new(ROOT).join(SETUP))
        .args(["--check-name", name])
        .output()
        .unwrap()
}

#[test]
fn the_wharf_client_takes_the_names_the_server_takes() {
    let (accepted, refused) = vectors();
    for (raw, stored) in &accepted {
        assert_eq!(station_name(raw).as_ref(), Some(stored), "{raw:?}");
    }
    for raw in &refused {
        assert_eq!(station_name(raw), None, "{raw:?}");
    }
}

#[test]
fn setup_takes_the_names_the_server_takes() {
    if !have_sh() {
        return;
    }
    let (accepted, refused) = vectors();
    for (raw, stored) in &accepted {
        let out = setup_check(raw);
        assert!(out.status.success(), "{raw:?}: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("{stored}\n"),
            "{raw:?}"
        );
    }
    for raw in &refused {
        let out = setup_check(raw);
        assert!(!out.status.success(), "{raw:?} was accepted");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.contains("is refused: a Station name is"), "{said}");
    }
}

/// The installer checks before it installs anything, so it has its own copy.
#[test]
fn the_installer_checks_names_as_setup_does() {
    let copy = |path: &str| {
        let text = std::fs::read_to_string(Path::new(ROOT).join(path)).unwrap();
        let rule = text.lines().find(|l| l.starts_with("NAME_RULE=")).unwrap();
        let start = text.find("\nvalid_grid_name() {").unwrap();
        let end = start + text[start..].find("\n}\n").unwrap();
        (rule.to_string(), text[start..end].to_string())
    };
    assert_eq!(copy(SETUP), copy(INSTALLER));
}

/// A boat name makes a name that passes the check.
#[test]
fn suggested_names_are_taken() {
    if !have_sh() {
        return;
    }
    for boat in [
        "Sea Witch",
        "Boat 1",
        "The Very Long Name Of A Very Small Boat",
    ] {
        let out = Command::new("/bin/sh")
            .arg(Path::new(ROOT).join(SETUP))
            .args(["--suggest-name", boat])
            .output()
            .unwrap();
        let name = String::from_utf8(out.stdout).unwrap();
        assert_eq!(station_name(&name).as_deref(), Some(name.trim_end()));
    }
}
