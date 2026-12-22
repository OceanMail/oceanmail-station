// SPDX-License-Identifier: AGPL-3.0-only
//! OCP 0.1 and 0.2 — OceanMail Custody Protocol, Rust implementation (prototype).
//!
//! 0.2 adds the two-way exchange (both sides offer and want in one call),
//! receiver PROGRESS, and is negotiated in HELLO; a 0.1 peer gets a 0.1
//! session.
//!
//! Wire format and session: `oceanmail-project`
//! `docs/specifications/ocp-draft.md` (ADR-014). Wire-compatible with the
//! Python S0 prototype `lab/s0-sim/ocp.py`.
//!
//! The Station's mail path is the `oceanmail-ocp station` service (station
//! #93). The in-daemon responder below is a lab switch, off by default:
//! nothing in the daemon uses it unless `OCEANMAIL_OCP` is set (see
//! [`OcpConfig::from_env`]).
//!
//! Analogy: Mercury is the courier van that signs for every box; this module
//! is the packing list, the "send me these" note and the receipt slip.
//!
//! Evidence rule: custody here means "the next hop holds a verified durable
//! copy". It is never delivery to a mailbox or a reader (ADR-005).

#![warn(missing_docs)]

// Station #155 documents `wire` and `tnc`, station #693 `session`; the
// other modules' docs are a follow-up (station #692), so missing_docs is
// allowed there until then.
#[allow(missing_docs)]
pub mod auth;
pub mod fec;
pub mod fec_store;
#[allow(missing_docs)]
pub mod keydir;
#[allow(missing_docs)]
pub mod mail_item;
#[allow(missing_docs)]
pub mod relay_retention;
pub mod session;
#[allow(missing_docs)]
pub mod store;
pub mod tnc;
pub mod wire;

use std::{collections::HashMap, path::PathBuf, time::Duration};

/// What the daemon does with OCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OcpMode {
    /// Default: no in-daemon responder (oceanmail-ocp.service carries mail).
    Off,
    /// Run an OCP responder on the Mercury TNC and hold received items in
    /// the OCP store. Received items are **not** handed to mail delivery
    /// yet; that hand-off is an open decision.
    Responder,
}

/// Daemon configuration for OCP, read from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OcpConfig {
    /// Whether the in-daemon responder runs.
    pub mode: OcpMode,
    /// Mercury TNC control port; the data port is the next one.
    pub tnc_port: u16,
    /// Our call sign and Station name, sent as `MYCALL` and in our HELLO.
    pub mycall: String,
    /// Directory of the durable item store.
    pub store_dir: PathBuf,
    /// Band announced in our HELLO.
    pub band: u8,
    /// Bands the responder accepts, indexed 0–3.
    pub accepted_bands: [bool; 4],
    /// Fixed deployment setting (ADR-009): Band 2 is sealed.
    pub sealing: bool,
    /// Idle guard: a session with no traffic for this long ends.
    pub guard: Duration,
    /// Largest item taken into the store; larger ones get CUSTODY 2.
    pub max_item_bytes: Option<u64>,
    /// ADR-026 §4 `peer_auth` policy; default `prefer` (station #311).
    /// With OCP on, only `require` is accepted outside lab mode (#340).
    pub peer_auth: session::PeerAuth,
    /// Lab mode (`OCEANMAIL_OCP_LAB=1`): the only mode that loads lab link
    /// keys.
    pub lab: bool,
    /// Lab link-key directory ([`keydir`]); lab mode only.
    pub lab_keys: Option<PathBuf>,
}

/// The environment variable that switches the in-daemon responder; every
/// other OCP variable starts with it.
pub const ENV_MODE: &str = "OCEANMAIL_OCP";

impl OcpConfig {
    /// Read `OCEANMAIL_OCP*` from the environment. Absent or `off` → OCP is
    /// off and nothing else is read. A bad value fails closed (error), never
    /// silently enables or disables.
    ///
    /// | Variable | Default | Meaning |
    /// |---|---|---|
    /// | `OCEANMAIL_OCP` | `off` | `off` or `responder` |
    /// | `OCEANMAIL_OCP_TNC_PORT` | `8300` | Mercury TNC control port (data = +1) |
    /// | `OCEANMAIL_OCP_MYCALL` | required | our callsign / station name |
    /// | `OCEANMAIL_OCP_STORE` | `<state dir>/ocp-store` | durable item store |
    /// | `OCEANMAIL_OCP_BAND` | `1` | band in our HELLO |
    /// | `OCEANMAIL_OCP_ACCEPT_BANDS` | the HELLO band | comma list, e.g. `0,1,3` |
    /// | `OCEANMAIL_OCP_SEALING` | required when on | `0` or `1`; must match the deployment |
    /// | `OCEANMAIL_OCP_GUARD_SECONDS` | `900` | idle guard |
    /// | `OCEANMAIL_OCP_MAX_ITEM_BYTES` | none | largest item taken into the store |
    /// | `OCEANMAIL_OCP_PEER_AUTH` | `prefer` | `off`, `prefer` or `require` (ADR-026 §4); outside lab mode only `require` starts |
    /// | `OCEANMAIL_OCP_LAB` | `0` | `1` = lab mode, needed for `OCEANMAIL_OCP_LAB_KEYS` |
    /// | `OCEANMAIL_OCP_LAB_KEYS` | none | lab link-key directory ([`keydir`]) |
    pub fn from_env(state_dir: &std::path::Path) -> Result<Self, String> {
        let vars: HashMap<String, String> = std::env::vars()
            .filter(|(k, _)| k.starts_with(ENV_MODE))
            .collect();
        Self::from_vars(&vars, state_dir)
    }

    /// [`OcpConfig::from_env`] over the given variables instead of the
    /// process environment.
    pub fn from_vars(
        vars: &HashMap<String, String>,
        state_dir: &std::path::Path,
    ) -> Result<Self, String> {
        let get = |k: &str| vars.get(k).map(|v| v.trim().to_string());
        let mode = match get(ENV_MODE).as_deref() {
            None | Some("") | Some("off") => OcpMode::Off,
            Some("responder") => OcpMode::Responder,
            Some(other) => return Err(format!("{ENV_MODE}={other:?}: expected off or responder")),
        };
        let band = match get("OCEANMAIL_OCP_BAND") {
            None => 1,
            Some(v) => parse_band(&v)?,
        };
        let mut accepted_bands = [false; 4];
        match get("OCEANMAIL_OCP_ACCEPT_BANDS") {
            None => accepted_bands[usize::from(band)] = true,
            Some(list) => {
                for part in list.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                    accepted_bands[usize::from(parse_band(part)?)] = true;
                }
            }
        }
        let sealing = match get("OCEANMAIL_OCP_SEALING").as_deref() {
            Some("0") => Some(false),
            Some("1") => Some(true),
            None => None,
            Some(other) => return Err(format!("OCEANMAIL_OCP_SEALING={other:?}: expected 0 or 1")),
        };
        let tnc_port = match get("OCEANMAIL_OCP_TNC_PORT") {
            None => 8300,
            Some(v) => v
                .parse::<u16>()
                .ok()
                .filter(|p| *p > 0 && *p < u16::MAX)
                .ok_or_else(|| format!("OCEANMAIL_OCP_TNC_PORT={v:?}: bad port"))?,
        };
        let guard = match get("OCEANMAIL_OCP_GUARD_SECONDS") {
            None => session::DEFAULT_GUARD,
            Some(v) => Duration::from_secs(
                v.parse::<u64>()
                    .ok()
                    .filter(|s| *s > 0)
                    .ok_or_else(|| format!("OCEANMAIL_OCP_GUARD_SECONDS={v:?}: bad value"))?,
            ),
        };
        let max_item_bytes = match get("OCEANMAIL_OCP_MAX_ITEM_BYTES") {
            None => None,
            Some(v) => Some(
                v.parse::<u64>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| format!("OCEANMAIL_OCP_MAX_ITEM_BYTES={v:?}: bad value"))?,
            ),
        };
        let peer_auth = match get("OCEANMAIL_OCP_PEER_AUTH").as_deref() {
            None | Some("") => session::PeerAuth::default(),
            Some(v) => v
                .parse()
                .map_err(|e| format!("OCEANMAIL_OCP_PEER_AUTH: {e}"))?,
        };
        let lab = match get("OCEANMAIL_OCP_LAB").as_deref() {
            None | Some("") | Some("0") => false,
            Some("1") => true,
            Some(other) => return Err(format!("OCEANMAIL_OCP_LAB={other:?}: expected 0 or 1")),
        };
        let lab_keys = get("OCEANMAIL_OCP_LAB_KEYS")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        if lab_keys.is_some() && !lab {
            return Err(
                "OCEANMAIL_OCP_LAB_KEYS: lab link keys are refused outside lab mode \
                 (OCEANMAIL_OCP_LAB=1)"
                    .into(),
            );
        }
        let mycall = get("OCEANMAIL_OCP_MYCALL").unwrap_or_default();
        let store_dir = get("OCEANMAIL_OCP_STORE")
            .map(PathBuf::from)
            .unwrap_or_else(|| state_dir.join("ocp-store"));
        if mode != OcpMode::Off {
            if mycall.is_empty() {
                return Err("OCEANMAIL_OCP_MYCALL is required when OCP is on".into());
            }
            // Sealing is a fixed deployment setting: never defaulted.
            if sealing.is_none() {
                return Err("OCEANMAIL_OCP_SEALING (0 or 1) is required when OCP is on".into());
            }
            // ADR-026 §4: `require` before any non-lab session; `off` is lab
            // and simulator only, `prefer` lab mail only (station #340).
            if !lab && peer_auth != session::PeerAuth::Require {
                return Err(format!(
                    "OCEANMAIL_OCP_PEER_AUTH={peer_auth}: outside lab mode the responder \
                     needs require (ADR-026 §4); set OCEANMAIL_OCP_PEER_AUTH=require, or \
                     OCEANMAIL_OCP_LAB=1 in a lab"
                ));
            }
        }
        Ok(Self {
            mode,
            tnc_port,
            mycall,
            store_dir,
            band,
            accepted_bands,
            sealing: sealing.unwrap_or(false),
            guard,
            max_item_bytes,
            peer_auth,
            lab,
            lab_keys,
        })
    }

    /// Load the lab link keys named by `OCEANMAIL_OCP_LAB_KEYS`, if any.
    pub fn load_lab_keys(&self) -> Result<Option<std::sync::Arc<keydir::LabKeys>>, String> {
        let Some(dir) = &self.lab_keys else {
            return Ok(None);
        };
        let mode = if self.lab {
            keydir::LabMode::Lab
        } else {
            keydir::LabMode::NotLab
        };
        keydir::LabKeys::open(dir, &self.mycall, mode, unix_now()).map(Some)
    }

    /// The session settings for the in-daemon responder.
    pub fn responder_config(&self) -> session::ResponderConfig {
        let mut c = session::ResponderConfig::new(self.mycall.clone(), self.band, self.sealing);
        c.accepted_bands = self.accepted_bands;
        c.idle_guard = self.guard;
        c.max_item_bytes = self.max_item_bytes;
        c.peer_auth = self.peer_auth;
        c
    }
}

/// Append the custody records a responder gave to a JSON-lines log, one
/// fsynced line each. Field names follow the prototype's
/// `custody-given.jsonl` (`peer`, `fp`, `status`, `repeat`, `ts`), plus
/// `impl` and `direction` (`answered`: custody given while answering a
/// call, as opposed to the Station caller path's `pulled`), and `peer_auth`
/// (ADR-026 §6: `authenticated(<key id>)` or `unauthenticated`).
pub fn append_custody_given(
    path: &std::path::Path,
    rep: &session::ResponderReport,
) -> std::io::Result<()> {
    use std::io::Write;
    if rep.custody_given.is_empty() {
        return Ok(());
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as f64
        / 1000.0;
    let mut lines = String::new();
    for e in &rep.custody_given {
        let rec = serde_json::json!({
            "peer": rep.peer_station,
            "fp": e.fp,
            "size": e.size,
            "status": e.status as u8,
            "repeat": e.repeat,
            "impl": "rust",
            "direction": "answered",
            "peer_auth": rep.peer_auth,
            "ts": ts,
        });
        lines.push_str(&format!("{rec}\n"));
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    f.write_all(lines.as_bytes())?;
    f.sync_all()
}

/// Daemon responder: serve OCP sessions on the Mercury TNC forever, holding
/// received items in the OCP store. Only started when `OCEANMAIL_OCP=responder`.
pub async fn run_responder(cfg: OcpConfig) {
    let store = match store::ItemStore::open(&cfg.store_dir) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "OCP responder not started: store {}: {e}",
                cfg.store_dir.display()
            );
            return;
        }
    };
    let mut rcfg = cfg.responder_config();
    match cfg.load_lab_keys() {
        Ok(k) => rcfg.link_keys = k,
        Err(e) => {
            eprintln!("OCP responder not started: lab link keys: {e}");
            return;
        }
    }
    let log = cfg.store_dir.with_file_name("ocp-custody-given.jsonl");
    let res = tnc::listen(cfg.tnc_port, &cfg.mycall, |data, signals| {
        let (rcfg, store, log) = (&rcfg, &store, &log);
        async move {
            let mut data = data;
            let (r, w) = data.split();
            let rep = session::respond(rcfg, store, signals, r, w).await;
            eprintln!(
                "OCP session from {:?} ({}): offered={} wanted={} custody_records={} end: {}",
                rep.peer_station,
                rep.peer_auth,
                rep.offered,
                rep.wanted,
                rep.custody_given.len(),
                rep.end
            );
            if let Err(e) = append_custody_given(log, &rep) {
                eprintln!("OCP custody log {}: {e}", log.display());
            }
            data
        }
    })
    .await;
    if let Err(e) = res {
        eprintln!("OCP responder stopped: {e}");
    }
}

/// Seconds since the Unix epoch (key expiry checks).
pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn parse_band(v: &str) -> Result<u8, String> {
    v.parse::<u8>()
        .ok()
        .filter(|b| *b <= 3)
        .ok_or_else(|| format!("band {v:?}: expected 0-3"))
}

#[cfg(test)]
mod conformance;
#[cfg(test)]
mod robustness;
#[cfg(test)]
mod tests;
