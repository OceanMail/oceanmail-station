//! Station console tool for ADR-013 device pairing.
//!
//! Whoever can run this as the Station service user already controls the
//! Station's state database, so it is the bootstrap path for the first admin
//! device. It never prints or stores a device secret: devices keep their
//! private keys, and only a SHA-256 of each pairing code is stored.
//!
//!   oceanmail-device-pairing start [--permission P]... [--state-db PATH] [--tls-dir PATH]
//!   oceanmail-device-pairing list [--state-db PATH]   (devices with key fingerprints)
//!   oceanmail-device-pairing revoke --device-id ID [--state-db PATH]
//!
//! Without --state-db or OCEANMAIL_STATE_DB it uses the packaged Station's
//! database (/var/lib/oceanmail-station/station.db) when that exists. It never
//! creates a database: a code minted into a fresh one would look valid but be
//! rejected by the running Station. Run it as the database's owner (the
//! `oceanmail` service user on a packaged Station), e.g. for the first
//! administrator device
//! `runuser -u oceanmail -- oceanmail-device-pairing start --permission station_admin`.
use oceanmail_station::lan_tls::default_tls_dir;
use oceanmail_station::{
    auth::StationPermission,
    default_state_db_path,
    devices::{create_pairing_code, list_devices_with_fingerprints, revoke_device},
    lan_tls::ca_fingerprint,
    now_unix, AnyError,
};
use std::{
    env, io,
    path::{Path, PathBuf},
};

const PACKAGED_STATE_DB: &str = "/var/lib/oceanmail-station/station.db";

fn default_db() -> PathBuf {
    if env::var_os("OCEANMAIL_STATE_DB").is_none() && Path::new(PACKAGED_STATE_DB).exists() {
        return PathBuf::from(PACKAGED_STATE_DB);
    }
    default_state_db_path()
}

/// Refuse a missing database, and one owned by another user (running as root
/// would leave root-owned -wal/-shm files the service cannot open).
fn check_db(path: &Path) -> Result<(), AnyError> {
    #[cfg(unix)]
    {
        // SAFETY: geteuid has no arguments or preconditions.
        let euid = unsafe { libc::geteuid() };
        check_db_as(path, euid)
    }
    #[cfg(not(unix))]
    check_db_exists(path).map(|_| ())
}

fn check_db_exists(path: &Path) -> Result<std::fs::Metadata, AnyError> {
    Ok(std::fs::metadata(path).map_err(|_| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "no Station state database at {}; start the Station first or pass --state-db",
                path.display()
            ),
        )
    })?)
}

/// `check_db` for a given effective uid, so the owner check is testable
/// without running as root.
#[cfg(unix)]
fn check_db_as(path: &Path, euid: u32) -> Result<(), AnyError> {
    use std::os::unix::fs::MetadataExt;
    let metadata = check_db_exists(path)?;
    if metadata.uid() != euid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} is owned by uid {}; run this tool as that user (e.g. runuser -u oceanmail --)",
                path.display(),
                metadata.uid()
            ),
        )
        .into());
    }
    Ok(())
}

fn usage() -> AnyError {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "usage: oceanmail-device-pairing start [--permission P]... | list | revoke --device-id ID  [--state-db PATH]",
    )
    .into()
}

fn main() -> Result<(), AnyError> {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut db_path = default_db();
    let mut permissions = Vec::new();
    let mut device_id = None;
    let mut tls_dir = None;
    let mut index = 1;
    while index < args.len() {
        let value = args.get(index + 1).ok_or_else(usage)?;
        match args[index].as_str() {
            "--state-db" => db_path = PathBuf::from(value),
            "--permission" => permissions.push(
                serde_json::from_value::<StationPermission>(serde_json::Value::String(
                    value.clone(),
                ))
                .map_err(|_| usage())?,
            ),
            "--device-id" => device_id = Some(value.clone()),
            "--tls-dir" => tls_dir = Some(PathBuf::from(value)),
            _ => return Err(usage()),
        }
        index += 2;
    }
    check_db(&db_path)?;
    match args.first().map(String::as_str) {
        Some("start") if device_id.is_none() => {
            let mut code =
                create_pairing_code(&db_path, &permissions, "station-console", now_unix())?;
            let tls_dir = tls_dir.unwrap_or_else(|| default_tls_dir(&db_path));
            code.ca_sha256 = ca_fingerprint(&tls_dir)?;
            println!("{}", serde_json::to_string(&code)?);
        }
        Some("list") if permissions.is_empty() && device_id.is_none() => {
            // Each device carries `key_fingerprint` (grouped SHA-256 of its
            // public key) to compare with the one the device shows.
            println!(
                "{}",
                serde_json::to_string(&list_devices_with_fingerprints(&db_path)?)?
            );
        }
        Some("revoke") if permissions.is_empty() => {
            let id = device_id.ok_or_else(usage)?;
            let revoked = revoke_device(&db_path, &id, "station-console", now_unix())?;
            println!(
                "{}",
                serde_json::json!({ "device_id": id, "revoked": revoked })
            );
            // The running daemon re-reads the device row on every request, so
            // revocation is effective immediately without a restart.
        }
        _ => return Err(usage()),
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn temp_db() -> PathBuf {
        let path = env::temp_dir().join(format!(
            "oceanmail-pairing-unit-{}.db",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&path, b"").unwrap();
        path
    }

    fn io_kind(error: AnyError) -> io::ErrorKind {
        error.downcast_ref::<io::Error>().expect("io::Error").kind()
    }

    #[test]
    fn missing_database_is_not_found_and_not_created() {
        let path = env::temp_dir().join(format!(
            "oceanmail-pairing-unit-{}.db",
            uuid::Uuid::new_v4()
        ));
        let error = check_db_as(&path, 0).unwrap_err();
        assert!(
            error.to_string().contains("no Station state database at"),
            "{error}"
        );
        assert_eq!(io_kind(error), io::ErrorKind::NotFound);
        assert!(!path.exists());
    }

    #[test]
    fn database_owned_by_another_uid_is_refused_with_its_owner() {
        let path = temp_db();
        let owner = std::fs::metadata(&path).unwrap().uid();
        let error = check_db_as(&path, owner.wrapping_add(1)).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains(&format!("is owned by uid {owner}")),
            "{message}"
        );
        assert!(message.contains("runuser -u oceanmail"), "{message}");
        assert_eq!(io_kind(error), io::ErrorKind::PermissionDenied);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn database_owned_by_this_uid_is_accepted() {
        let path = temp_db();
        let owner = std::fs::metadata(&path).unwrap().uid();
        check_db_as(&path, owner).unwrap();
        check_db(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
    }
}
