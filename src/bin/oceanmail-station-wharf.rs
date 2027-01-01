//! Operator's command for this Station's registration with the Wharf
//! (stations #808 and #813, `docs/STATION_WHARF_CONTRACT.md` sections 2, 3
//! and 5.1).
//!
//! ```text
//! oceanmail-station-wharf register --url https://HOST[:PORT] --call-sign NAME
//!                                  --ca-sha256 HEX [--replace] [--state-file PATH]
//! oceanmail-station-wharf status [--state-file PATH]
//! oceanmail-station-wharf renew [--state-file PATH]
//! oceanmail-station-wharf keys --directory-key KEY [--state-db PATH] [--state-file PATH]
//! ```
//!
//! Each command asks the Wharf once and prints one line of JSON. Nothing
//! runs in the background, and nothing here moves mail. Run it as the user
//! that owns the state file's directory (the `oceanmail` service user on a
//! packaged Station).
//!
//! Exit status: 0 done; 75 not now, try again later; 2 usage; 1 otherwise.

use oceanmail_station::{
    key_directory::{self, DirectoryKey, KeyDirectory},
    now_unix,
    wharf_client::{
        Registration, Requested, WharfClient, WharfError, WharfStore, WharfUrl, Whoami,
    },
};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::{env, process::ExitCode};

const STATE_FILE: &str = "/var/lib/oceanmail-station/wharf.json";
const STATE_DB: &str = "/var/lib/oceanmail-station/station.db";
const USAGE: &str = "usage: oceanmail-station-wharf register --url https://HOST[:PORT] \
--call-sign NAME --ca-sha256 HEX [--replace] | status | renew | \
keys --directory-key KEY [--state-db PATH]  [--state-file PATH]";
/// sysexits.h `EX_TEMPFAIL`.
const TRY_LATER: u8 = 75;

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Register {
        url: String,
        call_sign: String,
        ca_sha256: String,
        replace: bool,
    },
    Status,
    Renew,
    Keys {
        directory_key: String,
        state_db: Option<String>,
    },
}

fn parse(args: &[String]) -> Option<(Command, String)> {
    let (name, rest) = args.split_first()?;
    let (mut url, mut call_sign, mut ca_sha256, mut state_file) = (None, None, None, None);
    let (mut directory_key, mut state_db) = (None, None);
    let mut replace = false;
    let mut rest = rest.iter();
    while let Some(flag) = rest.next() {
        let slot = match flag.as_str() {
            "--replace" if !replace => {
                replace = true;
                continue;
            }
            "--url" => &mut url,
            "--call-sign" => &mut call_sign,
            "--ca-sha256" => &mut ca_sha256,
            "--state-file" => &mut state_file,
            "--directory-key" if name == "keys" => &mut directory_key,
            "--state-db" if name == "keys" => &mut state_db,
            _ => return None,
        };
        if slot.replace(rest.next()?.clone()).is_some() {
            return None;
        }
    }
    let command = match (name.as_str(), url, call_sign, ca_sha256) {
        ("register", Some(url), Some(call_sign), Some(ca_sha256)) => Command::Register {
            url,
            call_sign,
            ca_sha256,
            replace,
        },
        ("status", None, None, None) if !replace => Command::Status,
        ("renew", None, None, None) if !replace => Command::Renew,
        ("keys", None, None, None) if !replace => Command::Keys {
            directory_key: directory_key?,
            state_db,
        },
        _ => return None,
    };
    Some((command, state_file.unwrap_or_else(|| STATE_FILE.into())))
}

fn waiting(requested: &Requested) -> Value {
    json!({
        "state": "waiting_for_wharf_operator",
        "registration_id": requested.registration_id,
        "csr_sha256": requested.csr_sha256,
    })
}

fn registered(who: &Whoami) -> Value {
    json!({
        "state": "registered",
        "station_id": who.station_id,
        "call_sign": who.call_sign,
        "certificate_serial": who.certificate_serial,
        "certificate_not_after": who.certificate_not_after,
    })
}

async fn run(command: Command, state_file: &str) -> Result<Value, WharfError> {
    let store = WharfStore::new(state_file);
    let client = WharfClient::new(store.clone());
    match command {
        Command::Register {
            url,
            call_sign,
            ca_sha256,
            replace,
        } => client
            .register(
                &WharfUrl::parse(&url)?,
                &call_sign,
                &ca_sha256,
                replace,
                now_unix(),
            )
            .await
            .map(|requested| waiting(&requested)),
        Command::Status => {
            let state = store.load()?;
            if state.pending.is_none() {
                if state.current.is_none() {
                    return Ok(json!({"state": "not_registered"}));
                }
                return client.whoami().await.map(|who| registered(&who));
            }
            Ok(match client.poll().await? {
                Registration::Pending(requested) => waiting(&requested),
                Registration::Approved(who) => registered(&who),
                Registration::Rejected => json!({"state": "rejected_by_wharf_operator"}),
            })
        }
        Command::Renew => client.renew(now_unix()).await.map(|who| registered(&who)),
        Command::Keys {
            directory_key,
            state_db,
        } => {
            let key = DirectoryKey::parse(&directory_key).ok_or_else(|| {
                WharfError::Local(
                    "the directory key must be the public key that the Wharf's operator gave you"
                        .into(),
                )
            })?;
            let mut database = open_database(state_db)?;
            let added = client
                .fetch_keys(&KeyDirectory::new(key), &mut database, now_unix())
                .await?;
            for (place, why) in &added.refused {
                eprintln!(
                    "oceanmail-station-wharf: record {} refused: {why}",
                    place + 1
                );
            }
            for name in &added.conflicts {
                eprintln!(
                    "oceanmail-station-wharf: {name}: two different records with one serial; \
                     its key is not used. Tell the Wharf's operator."
                );
            }
            Ok(json!({
                "changed": added.changed,
                "conflicts": added.conflicts,
                "nothing_new": added.nothing_new,
                "refused": added.refused.len(),
            }))
        }
    }
}

/// The Station's database, which must exist: keys in a fresh one would never
/// be read.
fn open_database(path: Option<String>) -> Result<Connection, WharfError> {
    let path = path
        .or_else(|| env::var("OCEANMAIL_STATE_DB").ok())
        .unwrap_or_else(|| STATE_DB.into());
    let failed = |err| WharfError::Local(format!("Station database {path}: {err}"));
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let database = Connection::open_with_flags(&path, flags).map_err(failed)?;
    database
        .busy_timeout(std::time::Duration::from_secs(5))
        .and_then(|()| key_directory::initialize(&database))
        .map_err(failed)?;
    Ok(database)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some((command, state_file)) = parse(&args) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    match run(command, &state_file).await {
        Ok(line) => {
            println!("{line}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("oceanmail-station-wharf: {err}");
            if err.is_temporary() {
                ExitCode::from(TRY_LATER)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Option<(Command, String)> {
        parse(
            &line
                .split_whitespace()
                .map(String::from)
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn commands() {
        assert_eq!(args("status"), Some((Command::Status, STATE_FILE.into())));
        assert_eq!(
            args("renew --state-file /x/w.json"),
            Some((Command::Renew, "/x/w.json".into()))
        );
        assert_eq!(
            args("register --url https://w --replace --call-sign wdx1 --ca-sha256 ab"),
            Some((
                Command::Register {
                    url: "https://w".into(),
                    call_sign: "wdx1".into(),
                    ca_sha256: "ab".into(),
                    replace: true
                },
                STATE_FILE.into()
            ))
        );
        assert_eq!(
            args("keys --directory-key K --state-db /x/s.db"),
            Some((
                Command::Keys {
                    directory_key: "K".into(),
                    state_db: Some("/x/s.db".into())
                },
                STATE_FILE.into()
            ))
        );
        for bad in [
            "",
            "keys",
            "keys --directory-key K --url https://w",
            "status --directory-key K",
            "renew --state-db /x/s.db",
            "remove",
            "status --replace",
            "renew --url https://w",
            "register --url https://w --call-sign wdx1",
            "status --state-file",
            "status --state-file a --state-file b",
        ] {
            assert_eq!(args(bad), None, "{bad:?}");
        }
    }
}
