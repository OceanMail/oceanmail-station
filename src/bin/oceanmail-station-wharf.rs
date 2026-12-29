//! Operator's command for this Station's registration with the Wharf
//! (station #808, `docs/STATION_WHARF_CONTRACT.md` sections 2 and 3).
//!
//! ```text
//! oceanmail-station-wharf register --url https://HOST[:PORT] --call-sign NAME
//!                                  --ca-sha256 HEX [--replace] [--state-file PATH]
//! oceanmail-station-wharf status [--state-file PATH]
//! oceanmail-station-wharf renew [--state-file PATH]
//! ```
//!
//! Each command asks the Wharf once and prints one line of JSON. Nothing
//! runs in the background, and nothing here moves mail. Run it as the user
//! that owns the state file's directory (the `oceanmail` service user on a
//! packaged Station).
//!
//! Exit status: 0 done; 75 not now, try again later; 2 usage; 1 otherwise.

use oceanmail_station::{
    now_unix,
    wharf_client::{
        Registration, Requested, WharfClient, WharfError, WharfStore, WharfUrl, Whoami,
    },
};
use serde_json::{json, Value};
use std::{env, process::ExitCode};

const STATE_FILE: &str = "/var/lib/oceanmail-station/wharf.json";
const USAGE: &str = "usage: oceanmail-station-wharf register --url https://HOST[:PORT] \
--call-sign NAME --ca-sha256 HEX [--replace] | status | renew  [--state-file PATH]";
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
}

fn parse(args: &[String]) -> Option<(Command, String)> {
    let (name, rest) = args.split_first()?;
    let (mut url, mut call_sign, mut ca_sha256, mut state_file) = (None, None, None, None);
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
    }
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
        for bad in [
            "",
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
