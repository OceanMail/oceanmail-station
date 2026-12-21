//! Daemon-start check of the stored scheduler and repair state
//! ([`crate::scheduler_store`], [`crate::repair_store`]).
//!
//! [`open`] creates the `scheduler_store` and `repair_store` tables in the
//! Station's state database if they are missing, then loads both once to
//! prove the stored state is readable. `oceanmail-station` acts on none of
//! what is loaded; the link's route admission reads the same tables
//! ([`crate::ocp_scheduler`], `docs/LEASE_CONTROLLER.md`).
//!
//! A load that fails is reported as [`StoredState::Unknown`], never as an
//! empty store. An empty scheduler history would admit every route and give
//! every scope a clean share, and an empty repair state would re-send, so a
//! dispatcher must refuse automatic traffic while the state is unknown (the
//! link's route admission does). The daemon still starts in that case: it
//! dispatches nothing itself, and the Postfix observer and status API do
//! not depend on this state.
//! Failing to create the tables at all stops the daemon, like any other
//! state-database error at start.

use crate::delivery_repair::RepairPolicy;
use crate::{repair_store, scheduler_store};
use rusqlite::Connection;
use std::fmt;
use std::path::Path;
use std::time::Duration;

/// What the start-time load found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoredState {
    /// Both stores loaded exactly. Counts of stored entries.
    Readable {
        routes: usize,
        fairness_scopes: usize,
        repairs: usize,
    },
    /// A store could not be read back. Treat as "state unknown": never as
    /// empty, never as permission to send.
    Unknown { reason: String },
}

impl StoredState {
    pub fn is_known(&self) -> bool {
        matches!(self, StoredState::Readable { .. })
    }

    /// One line for the daemon's start log.
    pub fn summary(&self) -> String {
        match self {
            StoredState::Readable {
                routes,
                fairness_scopes,
                repairs,
            } => format!(
                "scheduling_state=readable routes={routes} fairness_scopes={fairness_scopes} repairs={repairs}"
            ),
            StoredState::Unknown { reason } => {
                format!("scheduling_state=unknown reason={reason:?}")
            }
        }
    }
}

/// The tables could not be created.
#[derive(Debug)]
pub struct InitError(String);

impl fmt::Display for InitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cannot create scheduling state tables: {}", self.0)
    }
}

impl std::error::Error for InitError {}

/// Create both stores' tables if missing, then load each once.
pub fn open(db_path: &Path, repair_policy: RepairPolicy) -> Result<StoredState, InitError> {
    let connection = Connection::open(db_path).map_err(|e| InitError(e.to_string()))?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(|e| InitError(e.to_string()))?;
    check(&connection, repair_policy)
}

/// [`open`] on an existing connection.
pub fn check(
    connection: &Connection,
    repair_policy: RepairPolicy,
) -> Result<StoredState, InitError> {
    scheduler_store::initialize(connection).map_err(|e| InitError(e.to_string()))?;
    repair_store::initialize(connection).map_err(|e| InitError(e.to_string()))?;

    let (routes, fairness) = match scheduler_store::load(connection) {
        Ok(loaded) => loaded,
        Err(e) => {
            return Ok(StoredState::Unknown {
                reason: e.to_string(),
            })
        }
    };
    let repairs = match repair_store::load_all(connection, repair_policy) {
        Ok(loaded) => loaded,
        Err(e) => {
            return Ok(StoredState::Unknown {
                reason: e.to_string(),
            })
        }
    };
    Ok(StoredState::Readable {
        routes: routes.entries.len(),
        fairness_scopes: fairness.entries.len(),
        repairs: repairs.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::station_policy::StationPolicy;

    fn policy() -> RepairPolicy {
        StationPolicy::load(&|_| None).unwrap().repair
    }

    #[test]
    fn first_start_creates_tables_and_reads_empty() {
        let c = Connection::open_in_memory().unwrap();
        let state = check(&c, policy()).unwrap();
        assert_eq!(
            state,
            StoredState::Readable {
                routes: 0,
                fairness_scopes: 0,
                repairs: 0
            }
        );
        // Second start on the same database is fine.
        assert!(check(&c, policy()).unwrap().is_known());
    }

    #[test]
    fn stored_rows_are_counted() {
        let c = Connection::open_in_memory().unwrap();
        check(&c, policy()).unwrap();
        c.execute_batch(
            "INSERT INTO scheduler_route_backoff VALUES ('r1', 1, '10', NULL);\n\
             INSERT INTO scheduler_fairness_usage VALUES ('local', 'a', '5');\n\
             INSERT INTO scheduler_fairness_usage VALUES ('relay', 'b', '7');",
        )
        .unwrap();
        assert_eq!(
            check(&c, policy()).unwrap(),
            StoredState::Readable {
                routes: 1,
                fairness_scopes: 2,
                repairs: 0
            }
        );
    }

    #[test]
    fn corrupt_scheduler_row_is_unknown_not_empty() {
        let c = Connection::open_in_memory().unwrap();
        check(&c, policy()).unwrap();
        c.execute(
            "INSERT INTO scheduler_route_backoff VALUES ('r', 1, '10', 'x')",
            [],
        )
        .unwrap();
        let state = check(&c, policy()).unwrap();
        assert!(!state.is_known(), "{state:?}");
        assert!(state.summary().starts_with("scheduling_state=unknown"));
    }

    #[test]
    fn corrupt_repair_row_is_unknown_not_empty() {
        let c = Connection::open_in_memory().unwrap();
        check(&c, policy()).unwrap();
        c.execute(
            "INSERT INTO delivery_repair VALUES ('m', 'waiting', '1', '5', '2')",
            [],
        )
        .unwrap();
        assert!(!check(&c, policy()).unwrap().is_known());
    }

    #[test]
    fn open_on_file_creates_tables() {
        let dir =
            std::env::temp_dir().join(format!("oceanmail-scheduling-state-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("station.db");
        let _ = std::fs::remove_file(&db);
        assert!(open(&db, policy()).unwrap().is_known());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
