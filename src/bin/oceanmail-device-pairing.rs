//! Station console tool for ADR-013 device pairing.
//!
//! Whoever can run this as the Station service user already controls the
//! Station's state database, so it is the bootstrap path for the first admin
//! device. It never prints or stores a device secret: devices keep their
//! private keys, and only each pairing code's SPAKE2 scalar is stored, for
//! the code's lifetime (station #782).
//!
//!   oceanmail-device-pairing start [--state-db PATH] [--tls-dir PATH]
//!   oceanmail-device-pairing waiting [--state-db PATH]   (devices waiting for approval)
//!   oceanmail-device-pairing approve --device-id ID [--permission P]... [--defaults no] [--state-db PATH]
//!   oceanmail-device-pairing refuse --device-id ID [--state-db PATH]
//!   oceanmail-device-pairing list [--state-db PATH]   (devices with key fingerprints)
//!   oceanmail-device-pairing revoke --device-id ID [--state-db PATH]
//!   oceanmail-device-pairing set-pin [--state-db PATH]   (reads the PIN from standard input)
//!   oceanmail-device-pairing clear-pin [--state-db PATH]
//!   oceanmail-device-pairing pin-status [--state-db PATH]
//!
//! The administrator PIN (station #876) is what a paired administrator
//! device also sends for a risky action. It is set and reset here only.
//! `set-pin` asks for it twice without showing it, or reads one line when
//! standard input is not a terminal; it is never an argument, which other
//! users of the machine could read.
//!
//! A code carries no permissions (station #769): the device pairs, asks for
//! access and waits; `approve` sets its permissions: the pairing defaults
//! (`personal_mail`, `own_dashboard`, station #770) and each `--permission`
//! named. `--defaults no` leaves the defaults out.
//!
//! Without --state-db or OCEANMAIL_STATE_DB it uses the packaged Station's
//! database (/var/lib/oceanmail-station/station.db) when that exists. It never
//! creates a database: a code minted into a fresh one would look valid but be
//! rejected by the running Station. Run it as the database's owner (the
//! `oceanmail` service user on a packaged Station), e.g. for the first
//! administrator device
//! `runuser -u oceanmail -- oceanmail-device-pairing start`, then, once the
//! device has paired, `waiting` and
//! `approve --device-id ID --permission station_admin`.
use oceanmail_station::lan_tls::default_tls_dir;
use oceanmail_station::{
    admin_pin::{clear_pin, pin_status, set_pin, PIN_MAX_DIGITS, PIN_MIN_DIGITS},
    auth::StationPermission,
    default_state_db_path,
    devices::{
        approve_device, create_pairing_code, list_devices_with_fingerprints, list_waiting_devices,
        refuse_device, revoke_device, CodeError, PairingLimits, DEFAULT_PAIRING_PERMISSIONS,
        MAX_PENDING_PAIRING_CODES,
    },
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
        "usage: oceanmail-device-pairing start | waiting | approve --device-id ID [--permission P]... [--defaults no] | refuse --device-id ID | list | revoke --device-id ID | set-pin | clear-pin | pin-status  [--state-db PATH]",
    )
    .into()
}

/// One line from standard input, without showing it when that is a terminal.
fn read_hidden(prompt: &str) -> io::Result<String> {
    eprint!("{prompt}");
    #[cfg(unix)]
    let _hidden = HiddenInput::start();
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    eprintln!();
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

/// Echo off for the terminal on standard input, back on when dropped.
/// Ctrl-C is off too meanwhile, so it can't leave the terminal without echo.
#[cfg(unix)]
struct HiddenInput(libc::termios);

#[cfg(unix)]
impl HiddenInput {
    fn start() -> Option<Self> {
        let mut settings = std::mem::MaybeUninit::<libc::termios>::uninit();
        // SAFETY: tcgetattr fills the struct it is given and is read only
        // after it reports success; tcsetattr only reads its argument.
        unsafe {
            if libc::tcgetattr(libc::STDIN_FILENO, settings.as_mut_ptr()) != 0 {
                return None;
            }
            let before = settings.assume_init();
            let mut hidden = before;
            hidden.c_lflag &= !(libc::ECHO | libc::ISIG);
            (libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &hidden) == 0)
                .then_some(Self(before))
        }
    }
}

#[cfg(unix)]
impl Drop for HiddenInput {
    fn drop(&mut self) {
        // SAFETY: self.0 is what tcgetattr returned for this terminal.
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &self.0) };
    }
}

fn read_new_pin() -> Result<String, AnyError> {
    use std::io::IsTerminal;
    if !io::stdin().is_terminal() {
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        return Ok(line.trim_end_matches(['\r', '\n']).to_string());
    }
    let pin = read_hidden(&format!(
        "New administrator PIN ({PIN_MIN_DIGITS} to {PIN_MAX_DIGITS} digits): "
    ))?;
    if read_hidden("The same PIN again: ")? != pin {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the two PINs differ; nothing was changed",
        )
        .into());
    }
    Ok(pin)
}

fn main() -> Result<(), AnyError> {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut db_path = default_db();
    let mut permissions = Vec::new();
    let mut device_id = None;
    let mut tls_dir = None;
    let mut defaults = None;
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
            "--defaults" => {
                defaults = Some(match value.as_str() {
                    "yes" => true,
                    "no" => false,
                    _ => return Err(usage()),
                })
            }
            _ => return Err(usage()),
        }
        index += 2;
    }
    if defaults.is_some() && args.first().map(String::as_str) != Some("approve") {
        return Err(usage());
    }
    check_db(&db_path)?;
    let limits =
        PairingLimits::from_env().map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    match args.first().map(String::as_str) {
        Some("start") if device_id.is_none() && permissions.is_empty() => {
            let mut code =
                match create_pairing_code(&db_path, "station-console", now_unix(), limits) {
                    Ok(code) => code,
                    Err(CodeError::Busy) => {
                        return Err(io::Error::other(format!(
                            "{MAX_PENDING_PAIRING_CODES} pairing codes are already pending; \
                         use or cancel one, or wait for one to expire"
                        ))
                        .into())
                    }
                    Err(CodeError::Storage) => {
                        return Err(io::Error::other("could not store the pairing code").into())
                    }
                };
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
        Some("waiting") if permissions.is_empty() && device_id.is_none() => {
            println!(
                "{}",
                serde_json::to_string(&list_waiting_devices(&db_path, limits, now_unix())?)?
            );
        }
        Some("approve") => {
            // The pairing defaults, unless `--defaults no`, and the
            // permissions named here: a device's request grants nothing, and
            // `station_admin` only when named.
            let id = device_id.ok_or_else(usage)?;
            if defaults.unwrap_or(true) {
                permissions.splice(0..0, DEFAULT_PAIRING_PERMISSIONS);
            }
            let approved = approve_device(
                &db_path,
                &id,
                &permissions,
                "station-console",
                limits,
                now_unix(),
            )?;
            println!(
                "{}",
                serde_json::json!({ "device_id": id, "approved": approved })
            );
        }
        Some("refuse") if permissions.is_empty() => {
            let id = device_id.ok_or_else(usage)?;
            let refused = refuse_device(&db_path, &id, "station-console", now_unix())?;
            println!(
                "{}",
                serde_json::json!({ "device_id": id, "refused": refused })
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
        Some("set-pin") if permissions.is_empty() && device_id.is_none() => {
            set_pin(&db_path, &read_new_pin()?, "station-console", now_unix())
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
            println!("{}", serde_json::json!({ "pin_set": true }));
        }
        Some("clear-pin") if permissions.is_empty() && device_id.is_none() => {
            let cleared = clear_pin(&db_path, "station-console", now_unix())?;
            println!("{}", serde_json::json!({ "pin_cleared": cleared }));
        }
        Some("pin-status") if permissions.is_empty() && device_id.is_none() => {
            println!(
                "{}",
                serde_json::to_string(&pin_status(&db_path, now_unix())?)?
            );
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
