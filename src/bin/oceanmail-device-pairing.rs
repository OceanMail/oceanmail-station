//! Station console tool for ADR-013 device pairing.
//!
//! Whoever can run this as the Station service user already controls the
//! Station's state database, so it is the bootstrap path for the first admin
//! device. It never prints or stores a device secret: devices keep their
//! private keys, and only a SHA-256 of each pairing code is stored.
//!
//!   oceanmail-device-pairing start [--permission P]... [--state-db PATH] [--tls-dir PATH]
//!   oceanmail-device-pairing list [--state-db PATH]
//!   oceanmail-device-pairing revoke --device-id ID [--state-db PATH]
use oceanmail_station::lan_tls::default_tls_dir;
use oceanmail_station::{
    auth::StationPermission,
    default_state_db_path,
    devices::{create_pairing_code, list_devices, revoke_device},
    lan_tls::ca_fingerprint,
    now_unix, AnyError,
};
use std::{env, io, path::PathBuf};

fn usage() -> AnyError {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "usage: oceanmail-device-pairing start [--permission P]... | list | revoke --device-id ID  [--state-db PATH]",
    )
    .into()
}

fn main() -> Result<(), AnyError> {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut db_path = default_state_db_path();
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
    match args.first().map(String::as_str) {
        Some("start") if device_id.is_none() => {
            let mut code =
                create_pairing_code(&db_path, &permissions, "station-console", now_unix())?;
            let tls_dir = tls_dir.unwrap_or_else(|| default_tls_dir(&db_path));
            code.ca_sha256 = ca_fingerprint(&tls_dir)?;
            println!("{}", serde_json::to_string(&code)?);
        }
        Some("list") if permissions.is_empty() && device_id.is_none() => {
            println!("{}", serde_json::to_string(&list_devices(&db_path)?)?);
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
