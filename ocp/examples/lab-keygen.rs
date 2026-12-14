// SPDX-License-Identifier: AGPL-3.0-only
//! Make a throwaway OCP lab link key (station #339, ADR-026 §7).
//!
//! ```text
//! OCEANMAIL_OCP_LAB=1 cargo run -p oceanmail-ocp --example lab-keygen -- DIR STATION
//! ```
//!
//! Writes `DIR/STATION.secret` (mode 0600) and `DIR/STATION.pub`, then
//! prints the public entry (the `.pub` file) to stdout for the peers. The
//! secret is never printed. Refused unless `OCEANMAIL_OCP_LAB=1`, and
//! refused if `DIR/STATION.secret` already exists. Exit 0 on success, 1 on
//! an error, 2 on bad arguments.

use oceanmail_ocp::keydir::{self, LabMode};
use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [dir, station] = args.as_slice() else {
        eprintln!("usage: OCEANMAIL_OCP_LAB=1 lab-keygen DIR STATION");
        return ExitCode::from(2);
    };
    let mode = if std::env::var("OCEANMAIL_OCP_LAB").as_deref() == Ok("1") {
        LabMode::Lab
    } else {
        LabMode::NotLab
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    match keydir::keygen(Path::new(dir), station, mode, now) {
        Ok(public) => {
            eprintln!("wrote {dir}/{station}.secret (mode 0600) and {dir}/{station}.pub; copy the .pub to each peer");
            print!("{public}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("lab-keygen: {e}");
            ExitCode::FAILURE
        }
    }
}
