//! The OCP selection policy built from the approval store (#169, ADR-016).
//!
//! [`ApprovalSelect::wants`] is the [`crate::ocp::session::Select`] for a
//! Station's inbox: an offered item is wanted only when it is registered,
//! approved (or downloading, so a broken transfer resumes) and offered at
//! exactly its notice's size. An unknown fingerprint, a waiting or declined
//! item, a size mismatch, a store error or a poisoned lock is not wanted:
//! the item gets no custody record and stays on offer for a later session.
//!
//! The store is read on every offered entry, so an approval made while
//! sessions run applies from the next OFFER.

use super::store;
use crate::ocp::wire::OfferEntry;
use rusqlite::Connection;
use std::sync::Mutex;

pub struct ApprovalSelect {
    connection: Mutex<Connection>,
}

impl ApprovalSelect {
    /// Use `connection` (the Station state database, with
    /// [`store::initialize`] already run) for every lookup.
    pub fn new(connection: Connection) -> Self {
        Self {
            connection: Mutex::new(connection),
        }
    }

    /// Whether to want this offered entry. Fails closed.
    pub fn wants(&self, entry: &OfferEntry) -> bool {
        let Ok(connection) = self.connection.lock() else {
            return false;
        };
        store::wanted(&connection, &entry.fp, entry.size).unwrap_or(false)
    }
}
