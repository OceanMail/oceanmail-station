//! Durable approve-before-transit state (#169, ADR-016 sections 4-5).
//!
//! Per (account, fingerprint) the store keeps the item's [`Notice`] and its
//! [`ItemRecord`]; per account it keeps the [`AutoApproveRules`] and the
//! address book's `auto_approve` flags. Every state an item enters is also
//! appended to an evidence table, one row per history entry, in the order
//! applied, so the trail and the record's history always agree. Every
//! change to an account's rules or address book is recorded too, with the
//! caller, the policy before and after, and the items it approved, even when
//! it approves nothing ([`policy_changes`]).
//!
//! Each call runs in one SQLite transaction: a refused transition, a
//! conflicting notice or a failed write leaves the database as it was.
//! Tables are created with `CREATE TABLE IF NOT EXISTS` on the Station's
//! state database, so the database schema version is unaffected.
//!
//! Stored values are account ids, fingerprints, sender addresses and sizes,
//! never message content.

use super::{
    evaluate, AddressBookEntry, ApprovalRule, ApprovedBy, AutoApproveRules, Evaluation, ItemRecord,
    ItemState, Notice, SizeLimits, TransitionError, WaitReason,
};
use crate::ocp::wire::Fingerprint;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::Serialize;
use std::fmt;

#[derive(Debug)]
pub enum ApprovalError {
    Sqlite(rusqlite::Error),
    /// A stored row cannot be read back. The state is unknown; callers must
    /// not treat the item as absent or approved.
    Corrupt(String),
    /// No item is registered for this account and fingerprint.
    UnknownItem,
    /// The fingerprint is already registered for this account with a
    /// different notice.
    NoticeConflict,
    Transition(TransitionError),
}

impl fmt::Display for ApprovalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApprovalError::Sqlite(e) => write!(f, "approval store: {e}"),
            ApprovalError::Corrupt(why) => write!(f, "approval store is corrupt: {why}"),
            ApprovalError::UnknownItem => write!(f, "no such item"),
            ApprovalError::NoticeConflict => {
                write!(f, "item already registered with a different notice")
            }
            ApprovalError::Transition(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for ApprovalError {}

impl From<rusqlite::Error> for ApprovalError {
    fn from(e: rusqlite::Error) -> Self {
        ApprovalError::Sqlite(e)
    }
}

impl From<TransitionError> for ApprovalError {
    fn from(e: TransitionError) -> Self {
        ApprovalError::Transition(e)
    }
}

/// Lower-case hex, as the OCP item store names files.
pub fn fingerprint_hex(fp: &Fingerprint) -> String {
    fp.iter().map(|b| format!("{b:02x}")).collect()
}

/// Parse 32 hex digits (either case). Anything else is `None`.
pub fn parse_fingerprint(text: &str) -> Option<Fingerprint> {
    if text.len() != 32 || !text.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut fp = [0u8; 16];
    for (i, b) in fp.iter_mut().enumerate() {
        *b = u8::from_str_radix(&text[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(fp)
}

/// One evidence row: a state the item entered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct EvidenceEntry {
    /// `None` for the first entry (`notice_received`).
    pub from_state: Option<String>,
    pub to_state: String,
    /// `user` or `rule` while the item is approved or later; else `None`.
    pub approved_by: Option<String>,
    /// The rule that approved it, when `approved_by` is `rule`.
    pub rule: Option<String>,
    /// Who caused this entry: the device user for a user decision or a rule
    /// change, `None` for the Station itself.
    pub actor: Option<String>,
    pub at_unix: i64,
}

/// Which part of an account's auto-approve policy a [`PolicyChange`] set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyKind {
    Rules,
    AddressBook,
}

impl PolicyKind {
    fn name(self) -> &'static str {
        match self {
            PolicyKind::Rules => "rules",
            PolicyKind::AddressBook => "address_book",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        match name {
            "rules" => Some(PolicyKind::Rules),
            "address_book" => Some(PolicyKind::AddressBook),
            _ => None,
        }
    }
}

/// One change to an account's rules or address book: who made it, when,
/// the policy before and after (as stored), and the items it approved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PolicyChange {
    pub kind: PolicyKind,
    /// [`AutoApproveRules`] for `rules`; the list of [`AddressBookEntry`]
    /// for `address_book`.
    pub old: serde_json::Value,
    pub new: serde_json::Value,
    /// The device user who made the change.
    pub actor: String,
    /// Fingerprints (hex) of the items the change approved, in order.
    pub newly_approved: Vec<String>,
    pub at_unix: i64,
}

/// Create the approval tables if they do not exist. Safe on every start.
pub fn initialize(connection: &Connection) -> Result<(), ApprovalError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS delivery_approval_items (\n\
             account_id TEXT NOT NULL CHECK (length(account_id) > 0),\n\
             fingerprint TEXT NOT NULL CHECK (length(fingerprint) = 32),\n\
             record_json TEXT NOT NULL,\n\
             PRIMARY KEY (account_id, fingerprint)\n\
         );\n\
         CREATE INDEX IF NOT EXISTS delivery_approval_items_fp\n\
             ON delivery_approval_items (fingerprint);\n\
         CREATE TABLE IF NOT EXISTS delivery_approval_rules (\n\
             account_id TEXT PRIMARY KEY NOT NULL,\n\
             rules_json TEXT NOT NULL\n\
         );\n\
         CREATE TABLE IF NOT EXISTS delivery_approval_address_book (\n\
             account_id TEXT NOT NULL,\n\
             address TEXT NOT NULL,\n\
             auto_approve INTEGER NOT NULL CHECK (auto_approve IN (0, 1)),\n\
             PRIMARY KEY (account_id, address)\n\
         );\n\
         CREATE TABLE IF NOT EXISTS delivery_approval_evidence (\n\
             seq INTEGER PRIMARY KEY AUTOINCREMENT,\n\
             account_id TEXT NOT NULL,\n\
             fingerprint TEXT NOT NULL,\n\
             from_state TEXT,\n\
             to_state TEXT NOT NULL,\n\
             approved_by TEXT,\n\
             rule TEXT,\n\
             actor TEXT,\n\
             at_unix INTEGER NOT NULL\n\
         );\n\
         CREATE INDEX IF NOT EXISTS delivery_approval_evidence_item\n\
             ON delivery_approval_evidence (account_id, fingerprint, seq);\n\
         CREATE TABLE IF NOT EXISTS delivery_approval_policy_evidence (\n\
             seq INTEGER PRIMARY KEY AUTOINCREMENT,\n\
             account_id TEXT NOT NULL CHECK (length(account_id) > 0),\n\
             kind TEXT NOT NULL CHECK (kind IN ('rules', 'address_book')),\n\
             old_json TEXT NOT NULL,\n\
             new_json TEXT NOT NULL,\n\
             actor TEXT NOT NULL,\n\
             newly_approved_json TEXT NOT NULL,\n\
             at_unix INTEGER NOT NULL\n\
         );\n\
         CREATE INDEX IF NOT EXISTS delivery_approval_policy_evidence_account\n\
             ON delivery_approval_policy_evidence (account_id, seq);",
    )?;
    Ok(())
}

fn corrupt(what: &str, e: impl fmt::Display) -> ApprovalError {
    ApprovalError::Corrupt(format!("{what}: {e}"))
}

fn read_record(tx: &Connection, account: &str, fp: &str) -> Result<ItemRecord, ApprovalError> {
    let json: Option<String> = tx
        .query_row(
            "SELECT record_json FROM delivery_approval_items \
             WHERE account_id = ?1 AND fingerprint = ?2",
            params![account, fp],
            |row| row.get(0),
        )
        .optional()?;
    parse_record(&json.ok_or(ApprovalError::UnknownItem)?)
}

/// A stored record is valid only if its history replays from
/// `notice_received` through legal transitions. Anything else (an empty
/// history, which would also make `state()` panic, or a skipped state) is
/// corrupt.
fn parse_record(json: &str) -> Result<ItemRecord, ApprovalError> {
    let stored: ItemRecord = serde_json::from_str(json).map_err(|e| corrupt("item", e))?;
    if stored.history.first() != Some(&ItemState::NoticeReceived) {
        return Err(ApprovalError::Corrupt("item history".into()));
    }
    let mut replay = ItemRecord::notice_received(stored.notice.clone());
    for step in &stored.history[1..] {
        replay.push(*step).map_err(|e| corrupt("item history", e))?;
    }
    Ok(stored)
}

/// The rule's evidence name (the same text as its serde form).
fn rule_name(rule: ApprovalRule) -> &'static str {
    match rule {
        ApprovalRule::SenderInAddressBook => "sender_in_address_book",
        ApprovalRule::SenderInAutoApproveGroup => "sender_in_auto_approve_group",
        ApprovalRule::MessageUnderSizeLimit => "message_under_size_limit",
        ApprovalRule::AttachmentsUnderSizeLimit => "attachments_under_size_limit",
    }
}

/// Rules and address book for one account. No stored rules = all off.
fn read_policy(
    tx: &Connection,
    account: &str,
) -> Result<(AutoApproveRules, Vec<AddressBookEntry>), ApprovalError> {
    let rules = tx
        .query_row(
            "SELECT rules_json FROM delivery_approval_rules WHERE account_id = ?1",
            params![account],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|j| serde_json::from_str(&j).map_err(|e| corrupt("rules", e)))
        .transpose()?
        .unwrap_or_default();
    let mut stmt = tx.prepare(
        "SELECT address, auto_approve FROM delivery_approval_address_book \
         WHERE account_id = ?1 ORDER BY address",
    )?;
    let book = stmt
        .query_map(params![account], |row| {
            Ok(AddressBookEntry {
                address: row.get(0)?,
                auto_approve: row.get::<_, i64>(1)? == 1,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok((rules, book))
}

/// Write the record and one evidence row for every history entry not yet
/// in the trail (`known` = entries already recorded).
fn write_record(
    tx: &Transaction<'_>,
    account: &str,
    fp: &str,
    record: &ItemRecord,
    known: usize,
    actor: Option<&str>,
    now_unix: i64,
) -> Result<(), ApprovalError> {
    let json = serde_json::to_string(record).map_err(|e| corrupt("item", e))?;
    tx.execute(
        "INSERT INTO delivery_approval_items (account_id, fingerprint, record_json) \
         VALUES (?1, ?2, ?3) \
         ON CONFLICT (account_id, fingerprint) DO UPDATE SET record_json = excluded.record_json",
        params![account, fp, json],
    )?;
    for i in known..record.history.len() {
        let to = record.history[i];
        let from = i.checked_sub(1).map(|p| record.history[p].name());
        let by = match to {
            ItemState::Approved { by, .. }
            | ItemState::DownloadInProgress { by, .. }
            | ItemState::Downloaded { by, .. } => Some(by),
            ItemState::NoticeReceived | ItemState::Declined => None,
        };
        let (approved_by, rule) = match by {
            Some(ApprovedBy::User) => (Some("user".to_string()), None),
            Some(ApprovedBy::Rule(r)) => (Some("rule".to_string()), Some(rule_name(r).to_string())),
            None => (None, None),
        };
        tx.execute(
            "INSERT INTO delivery_approval_evidence \
             (account_id, fingerprint, from_state, to_state, approved_by, rule, actor, at_unix) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                account,
                fp,
                from,
                to.name(),
                approved_by,
                rule,
                actor,
                now_unix
            ],
        )?;
    }
    Ok(())
}

/// Register an item at enqueue: record `notice_received`, then apply the
/// account's rules at once. A rule approval waits for `waiting`.
/// Registering the same notice again changes nothing and returns the
/// current state; a different notice for the same item is refused.
pub fn register(
    connection: &mut Connection,
    account: &str,
    fp: &Fingerprint,
    notice: &Notice,
    limits: &SizeLimits,
    waiting: WaitReason,
    now_unix: i64,
) -> Result<ItemState, ApprovalError> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let key = fingerprint_hex(fp);
    match read_record(&tx, account, &key) {
        Ok(existing) if existing.notice == *notice => return Ok(existing.state()),
        Ok(_) => return Err(ApprovalError::NoticeConflict),
        Err(ApprovalError::UnknownItem) => {}
        Err(e) => return Err(e),
    }
    let (rules, book) = read_policy(&tx, account)?;
    let mut record = ItemRecord::notice_received(notice.clone());
    record.apply_rules(evaluate(notice, &rules, &book, limits), waiting)?;
    write_record(&tx, account, &key, &record, 0, None, now_unix)?;
    tx.commit()?;
    Ok(record.state())
}

/// Load one item, change it with `change`, and store it with its new
/// evidence. A refused change writes nothing.
fn apply(
    connection: &mut Connection,
    account: &str,
    fp: &Fingerprint,
    actor: Option<&str>,
    now_unix: i64,
    change: impl FnOnce(&mut ItemRecord) -> Result<(), TransitionError>,
) -> Result<ItemState, ApprovalError> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let key = fingerprint_hex(fp);
    let mut record = read_record(&tx, account, &key)?;
    let known = record.history.len();
    change(&mut record)?;
    write_record(&tx, account, &key, &record, known, actor, now_unix)?;
    tx.commit()?;
    Ok(record.state())
}

/// The user approved the item on a device. Only a pending item
/// (`notice_received`) can be approved here, checked in the same
/// transaction as the write: approving an item already approved, by the
/// user or by a rule, is a [`TransitionError`] and writes nothing, so it
/// never adds a second approval or replaces the scheduler's wait reason.
pub fn user_approve(
    connection: &mut Connection,
    account: &str,
    fp: &Fingerprint,
    waiting: WaitReason,
    actor: &str,
    now_unix: i64,
) -> Result<ItemState, ApprovalError> {
    apply(connection, account, fp, Some(actor), now_unix, |r| {
        let current = r.state();
        if current != ItemState::NoticeReceived {
            return Err(TransitionError {
                from: current.name(),
                to: "approved",
            });
        }
        r.user_approved(waiting)
    })
}

/// The user declined the item on a device.
pub fn user_decline(
    connection: &mut Connection,
    account: &str,
    fp: &Fingerprint,
    actor: &str,
    now_unix: i64,
) -> Result<ItemState, ApprovalError> {
    apply(connection, account, fp, Some(actor), now_unix, |r| {
        r.user_declined()
    })
}

/// Transit progress: bytes received and durable so far.
pub fn record_progress(
    connection: &mut Connection,
    account: &str,
    fp: &Fingerprint,
    bytes_received: u64,
    now_unix: i64,
) -> Result<ItemState, ApprovalError> {
    let total = |r: &ItemRecord| r.notice.message_bytes;
    apply(connection, account, fp, None, now_unix, |r| {
        r.progress(bytes_received, total(r))
    })
}

/// Every byte is held and the fingerprint verified.
pub fn record_downloaded(
    connection: &mut Connection,
    account: &str,
    fp: &Fingerprint,
    now_unix: i64,
) -> Result<ItemState, ApprovalError> {
    apply(connection, account, fp, None, now_unix, |r| r.downloaded())
}

/// Station #358: record what an OCP session did with an offered item, for
/// every account whose record of `fp` is approved or downloading. `held`
/// is the bytes durably stored so far; `custody_stored` is `Some(size)`
/// when this Station gave CUSTODY 0 (stored) for it, verified at `size`
/// bytes. Returns how many records changed.
///
/// - Bytes held and more than last recorded: `download_in_progress` with
///   that count (the first stored byte starts it; a resume only moves it
///   forward).
/// - CUSTODY 0: progress at the full size if not yet recorded, then
///   `downloaded`, once. A repeated custody slip for an item already
///   downloaded changes nothing. Only a record whose notice declared the
///   verified size completes: another account's notice of the same
///   fingerprint with a different size is left as it was.
///
/// `downloaded` means held and verified here, as CUSTODY 0 does (ADR-005):
/// it says nothing about delivery to the recipient's mailbox. Declined,
/// pending and unknown records are left alone. Each change is one evidence
/// row with its time, all in one transaction.
pub fn record_transit(
    connection: &mut Connection,
    fp: &Fingerprint,
    held: u64,
    custody_stored: Option<u64>,
    now_unix: i64,
) -> Result<usize, ApprovalError> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let key = fingerprint_hex(fp);
    let accounts: Vec<String> = tx
        .prepare(
            "SELECT account_id FROM delivery_approval_items \
             WHERE fingerprint = ?1 ORDER BY account_id",
        )?
        .query_map(params![key], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut changed = 0;
    for account in accounts {
        let mut record = read_record(&tx, &account, &key)?;
        let total = record.notice.message_bytes;
        let last = match record.state() {
            ItemState::Approved { .. } => None,
            ItemState::DownloadInProgress { bytes_received, .. } => Some(bytes_received),
            _ => continue,
        };
        let known = record.history.len();
        if let Some(verified) = custody_stored {
            if verified != total {
                continue;
            }
            if last != Some(total) {
                record.progress(total, total)?;
            }
            record.downloaded()?;
        } else if held > 0 && held <= total && last.is_none_or(|l| held > l) {
            record.progress(held, total)?;
        } else {
            continue;
        }
        write_record(&tx, &account, &key, &record, known, None, now_unix)?;
        changed += 1;
    }
    tx.commit()?;
    Ok(changed)
}

/// Re-evaluate every item of `account` still in `notice_received` against
/// the stored policy. Only approves; returns the newly approved items.
fn reevaluate(
    tx: &Transaction<'_>,
    account: &str,
    limits: &SizeLimits,
    waiting: WaitReason,
    actor: &str,
    now_unix: i64,
) -> Result<Vec<Fingerprint>, ApprovalError> {
    let (rules, book) = read_policy(tx, account)?;
    let keys: Vec<String> = tx
        .prepare(
            "SELECT fingerprint FROM delivery_approval_items \
             WHERE account_id = ?1 ORDER BY fingerprint",
        )?
        .query_map(params![account], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut approved = Vec::new();
    for key in keys {
        let mut record = read_record(tx, account, &key)?;
        if record.state() != ItemState::NoticeReceived {
            continue;
        }
        let evaluation = evaluate(&record.notice, &rules, &book, limits);
        if let Evaluation::AutoApproved(_) = evaluation {
            let known = record.history.len();
            record.apply_rules(evaluation, waiting)?;
            write_record(tx, account, &key, &record, known, Some(actor), now_unix)?;
            approved.push(parse_fingerprint(&key).ok_or_else(|| corrupt("fingerprint", &key))?);
        }
    }
    Ok(approved)
}

/// One part of an account's stored policy, as JSON: the rules, or the
/// address book as stored (one entry per address, sorted).
fn policy_json(tx: &Connection, account: &str, kind: PolicyKind) -> Result<String, ApprovalError> {
    let (rules, book) = read_policy(tx, account)?;
    match kind {
        PolicyKind::Rules => serde_json::to_string(&rules),
        PolicyKind::AddressBook => serde_json::to_string(&book),
    }
    .map_err(|e| corrupt("policy", e))
}

/// The stored rules as [`set_rules`] audits them before replacing them: as
/// [`policy_json`] when they decode. When they don't (station #578), the
/// old value is recorded as unreadable, with the decode error and the stored
/// text's length and SHA-256, and the replacement is still written: a valid
/// update must be able to repair bad rules, not fail on them.
fn old_rules_json(tx: &Connection, account: &str) -> Result<String, ApprovalError> {
    let raw: Option<String> = tx
        .query_row(
            "SELECT rules_json FROM delivery_approval_rules WHERE account_id = ?1",
            params![account],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return policy_json(tx, account, PolicyKind::Rules);
    };
    match serde_json::from_str::<AutoApproveRules>(&raw) {
        Ok(rules) => serde_json::to_string(&rules),
        Err(e) => serde_json::to_string(&serde_json::json!({
            "unreadable": e.to_string(),
            "bytes": raw.len(),
            "sha256": sha256_hex(raw.as_bytes()),
        })),
    }
    .map_err(|e| corrupt("policy", e))
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Append one [`PolicyChange`] in the caller's transaction, after the new
/// policy is written: `old_json` is [`policy_json`] from before the write.
fn record_policy_change(
    tx: &Transaction<'_>,
    account: &str,
    kind: PolicyKind,
    old_json: String,
    approved: &[Fingerprint],
    actor: &str,
    now_unix: i64,
) -> Result<(), ApprovalError> {
    let new_json = policy_json(tx, account, kind)?;
    let approved: Vec<String> = approved.iter().map(fingerprint_hex).collect();
    let approved = serde_json::to_string(&approved).map_err(|e| corrupt("policy", e))?;
    tx.execute(
        "INSERT INTO delivery_approval_policy_evidence \
         (account_id, kind, old_json, new_json, actor, newly_approved_json, at_unix) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            account,
            kind.name(),
            old_json,
            new_json,
            actor,
            approved,
            now_unix
        ],
    )?;
    Ok(())
}

/// Replace an account's rules and re-evaluate its waiting items. The change
/// is recorded with the caller ([`policy_changes`]) whatever it approves.
pub fn set_rules(
    connection: &mut Connection,
    account: &str,
    rules: &AutoApproveRules,
    limits: &SizeLimits,
    waiting: WaitReason,
    actor: &str,
    now_unix: i64,
) -> Result<Vec<Fingerprint>, ApprovalError> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let old = old_rules_json(&tx, account)?;
    let json = serde_json::to_string(rules).map_err(|e| corrupt("rules", e))?;
    tx.execute(
        "INSERT INTO delivery_approval_rules (account_id, rules_json) VALUES (?1, ?2) \
         ON CONFLICT (account_id) DO UPDATE SET rules_json = excluded.rules_json",
        params![account, json],
    )?;
    let approved = reevaluate(&tx, account, limits, waiting, actor, now_unix)?;
    record_policy_change(
        &tx,
        account,
        PolicyKind::Rules,
        old,
        &approved,
        actor,
        now_unix,
    )?;
    tx.commit()?;
    Ok(approved)
}

/// Replace an account's address book and re-evaluate its waiting items. The
/// change is recorded with the caller ([`policy_changes`]) whatever it
/// approves.
pub fn set_address_book(
    connection: &mut Connection,
    account: &str,
    book: &[AddressBookEntry],
    limits: &SizeLimits,
    waiting: WaitReason,
    actor: &str,
    now_unix: i64,
) -> Result<Vec<Fingerprint>, ApprovalError> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let old = policy_json(&tx, account, PolicyKind::AddressBook)?;
    tx.execute(
        "DELETE FROM delivery_approval_address_book WHERE account_id = ?1",
        params![account],
    )?;
    for e in book {
        tx.execute(
            "INSERT INTO delivery_approval_address_book (account_id, address, auto_approve) \
             VALUES (?1, ?2, ?3) \
             ON CONFLICT (account_id, address) DO UPDATE \
             SET auto_approve = max(auto_approve, excluded.auto_approve)",
            params![account, e.address, e.auto_approve as i64],
        )?;
    }
    let approved = reevaluate(&tx, account, limits, waiting, actor, now_unix)?;
    record_policy_change(
        &tx,
        account,
        PolicyKind::AddressBook,
        old,
        &approved,
        actor,
        now_unix,
    )?;
    tx.commit()?;
    Ok(approved)
}

/// The account's stored rules (all off when none are stored).
pub fn rules(connection: &Connection, account: &str) -> Result<AutoApproveRules, ApprovalError> {
    Ok(read_policy(connection, account)?.0)
}

/// One item, or `UnknownItem`.
pub fn item(
    connection: &Connection,
    account: &str,
    fp: &Fingerprint,
) -> Result<ItemRecord, ApprovalError> {
    read_record(connection, account, &fingerprint_hex(fp))
}

/// Every item of an account, by fingerprint.
pub fn items(
    connection: &Connection,
    account: &str,
) -> Result<Vec<(Fingerprint, ItemRecord)>, ApprovalError> {
    let keys: Vec<String> = connection
        .prepare(
            "SELECT fingerprint FROM delivery_approval_items \
             WHERE account_id = ?1 ORDER BY fingerprint",
        )?
        .query_map(params![account], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    keys.into_iter()
        .map(|k| {
            let fp = parse_fingerprint(&k).ok_or_else(|| corrupt("fingerprint", &k))?;
            Ok((fp, read_record(connection, account, &k)?))
        })
        .collect()
}

/// One item's evidence trail, oldest first. Empty for an unknown item.
pub fn evidence(
    connection: &Connection,
    account: &str,
    fp: &Fingerprint,
) -> Result<Vec<EvidenceEntry>, ApprovalError> {
    let mut stmt = connection.prepare(
        "SELECT from_state, to_state, approved_by, rule, actor, at_unix \
         FROM delivery_approval_evidence \
         WHERE account_id = ?1 AND fingerprint = ?2 ORDER BY seq",
    )?;
    let rows = stmt
        .query_map(params![account, fingerprint_hex(fp)], |row| {
            Ok(EvidenceEntry {
                from_state: row.get(0)?,
                to_state: row.get(1)?,
                approved_by: row.get(2)?,
                rule: row.get(3)?,
                actor: row.get(4)?,
                at_unix: row.get(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Every rule and address-book change of an account, oldest first. Empty
/// when none was made. A row that cannot be read back is `Corrupt`.
pub fn policy_changes(
    connection: &Connection,
    account: &str,
) -> Result<Vec<PolicyChange>, ApprovalError> {
    let mut stmt = connection.prepare(
        "SELECT kind, old_json, new_json, actor, newly_approved_json, at_unix \
         FROM delivery_approval_policy_evidence WHERE account_id = ?1 ORDER BY seq",
    )?;
    let rows = stmt
        .query_map(params![account], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(kind, old, new, actor, approved, at_unix)| {
            let json = |text: &str| {
                serde_json::from_str::<serde_json::Value>(text)
                    .map_err(|e| corrupt("policy change", e))
            };
            Ok(PolicyChange {
                kind: PolicyKind::parse(&kind)
                    .ok_or_else(|| corrupt("policy change kind", &kind))?,
                old: json(&old)?,
                new: json(&new)?,
                actor,
                newly_approved: serde_json::from_str(&approved)
                    .map_err(|e| corrupt("policy change", e))?,
                at_unix,
            })
        })
        .collect()
}

/// Whether an offered item of this fingerprint and size may be wanted:
/// some account has it approved or downloading (a resume), and the size is
/// that account's notice size. Errors propagate; [`super::select`] turns
/// them into "not wanted".
pub fn wanted(connection: &Connection, fp: &Fingerprint, size: u64) -> Result<bool, ApprovalError> {
    let mut stmt = connection
        .prepare("SELECT record_json FROM delivery_approval_items WHERE fingerprint = ?1")?;
    let rows = stmt
        .query_map(params![fingerprint_hex(fp)], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for json in rows {
        let record = parse_record(&json)?;
        let transit = matches!(
            record.state(),
            ItemState::Approved { .. } | ItemState::DownloadInProgress { .. }
        );
        if transit && record.notice.message_bytes == size {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ocp::wire::OfferEntry;

    const LIMITS: SizeLimits = SizeLimits {
        message_bytes: Some(1_000),
        attachment_bytes: None,
    };
    const FP_A: Fingerprint = [0xa1; 16];
    const FP_B: Fingerprint = [0xb2; 16];

    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        initialize(&c).unwrap();
        initialize(&c).unwrap(); // idempotent
        c
    }

    fn notice(sender: &str, bytes: u64) -> Notice {
        Notice {
            sender: sender.into(),
            message_bytes: bytes,
            attachment_bytes: vec![],
        }
    }

    fn names(c: &Connection, account: &str, fp: &Fingerprint) -> Vec<String> {
        evidence(c, account, fp)
            .unwrap()
            .into_iter()
            .map(|e| e.to_state)
            .collect()
    }

    /// AC 6: the trail is the history, entry for entry.
    fn assert_trail_matches(c: &Connection, account: &str, fp: &Fingerprint) {
        let record = item(c, account, fp).unwrap();
        let trail = evidence(c, account, fp).unwrap();
        assert_eq!(trail.len(), record.history.len());
        for (i, (e, s)) in trail.iter().zip(&record.history).enumerate() {
            assert_eq!(e.to_state, s.name());
            let prev = i
                .checked_sub(1)
                .map(|p| record.history[p].name().to_string());
            assert_eq!(e.from_state, prev);
        }
    }

    #[test]
    fn register_with_no_rules_waits() {
        let mut c = db();
        let st = register(
            &mut c,
            "ann",
            &FP_A,
            &notice("x@y.test", 10),
            &LIMITS,
            WaitReason::Queued,
            1,
        )
        .unwrap();
        assert_eq!(st, ItemState::NoticeReceived);
        assert_eq!(names(&c, "ann", &FP_A), ["notice_received"]);
        assert!(!wanted(&c, &FP_A, 10).unwrap());
    }

    #[test]
    fn register_applies_rules_at_once_and_records_the_rule() {
        let mut c = db();
        let r = AutoApproveRules {
            message_under_size_limit: true,
            ..Default::default()
        };
        set_rules(&mut c, "ann", &r, &LIMITS, WaitReason::Queued, "ann", 1).unwrap();
        let st = register(
            &mut c,
            "ann",
            &FP_A,
            &notice("x@y.test", 10),
            &LIMITS,
            WaitReason::NoLink,
            2,
        )
        .unwrap();
        assert_eq!(
            st,
            ItemState::Approved {
                by: ApprovedBy::Rule(ApprovalRule::MessageUnderSizeLimit),
                waiting: WaitReason::NoLink
            }
        );
        let trail = evidence(&c, "ann", &FP_A).unwrap();
        assert_eq!(trail[1].approved_by.as_deref(), Some("rule"));
        assert_eq!(trail[1].rule.as_deref(), Some("message_under_size_limit"));
        assert_eq!(trail[1].actor, None);
        assert_eq!(trail[1].at_unix, 2);
        assert_trail_matches(&c, "ann", &FP_A);
    }

    #[test]
    fn register_is_idempotent_and_refuses_a_different_notice() {
        let mut c = db();
        register(
            &mut c,
            "ann",
            &FP_A,
            &notice("x@y.test", 10),
            &LIMITS,
            WaitReason::Queued,
            1,
        )
        .unwrap();
        register(
            &mut c,
            "ann",
            &FP_A,
            &notice("x@y.test", 10),
            &LIMITS,
            WaitReason::Queued,
            2,
        )
        .unwrap();
        assert_eq!(names(&c, "ann", &FP_A), ["notice_received"]);
        assert!(matches!(
            register(
                &mut c,
                "ann",
                &FP_A,
                &notice("x@y.test", 11),
                &LIMITS,
                WaitReason::Queued,
                3
            ),
            Err(ApprovalError::NoticeConflict)
        ));
        // Same fingerprint, other account: its own record.
        register(
            &mut c,
            "bob",
            &FP_A,
            &notice("x@y.test", 10),
            &LIMITS,
            WaitReason::Queued,
            4,
        )
        .unwrap();
        assert_eq!(items(&c, "bob").unwrap().len(), 1);
    }

    #[test]
    fn rule_change_reevaluates_only_waiting_items_and_only_approves() {
        let mut c = db();
        register(
            &mut c,
            "ann",
            &FP_A,
            &notice("x@y.test", 10),
            &LIMITS,
            WaitReason::Queued,
            1,
        )
        .unwrap();
        register(
            &mut c,
            "ann",
            &FP_B,
            &notice("x@y.test", 20),
            &LIMITS,
            WaitReason::Queued,
            1,
        )
        .unwrap();
        user_decline(&mut c, "ann", &FP_B, "ann-phone", 2).unwrap();
        let r = AutoApproveRules {
            message_under_size_limit: true,
            ..Default::default()
        };
        let newly = set_rules(
            &mut c,
            "ann",
            &r,
            &LIMITS,
            WaitReason::Queued,
            "ann-phone",
            3,
        )
        .unwrap();
        assert_eq!(newly, vec![FP_A]);
        assert_eq!(item(&c, "ann", &FP_B).unwrap().state(), ItemState::Declined);
        assert_eq!(
            evidence(&c, "ann", &FP_A).unwrap()[1].actor.as_deref(),
            Some("ann-phone")
        );
        // Turning the rule off again never un-approves.
        let none = set_rules(
            &mut c,
            "ann",
            &AutoApproveRules::default(),
            &LIMITS,
            WaitReason::Queued,
            "ann",
            4,
        )
        .unwrap();
        assert!(none.is_empty());
        assert!(matches!(
            item(&c, "ann", &FP_A).unwrap().state(),
            ItemState::Approved { .. }
        ));
        assert_trail_matches(&c, "ann", &FP_A);
        assert_trail_matches(&c, "ann", &FP_B);
    }

    /// #317: every rule change records the caller, the rules before and
    /// after and what it approved, including a change that approves nothing.
    #[test]
    fn rule_changes_are_recorded_even_when_nothing_is_approved() {
        let mut c = db();
        register(
            &mut c,
            "ann",
            &FP_A,
            &notice("x@y.test", 10),
            &LIMITS,
            WaitReason::Queued,
            1,
        )
        .unwrap();
        assert!(policy_changes(&c, "ann").unwrap().is_empty());
        let size = AutoApproveRules {
            message_under_size_limit: true,
            ..Default::default()
        };
        set_rules(
            &mut c,
            "ann",
            &size,
            &LIMITS,
            WaitReason::Queued,
            "ann-phone",
            2,
        )
        .unwrap();
        let off = AutoApproveRules::default();
        set_rules(
            &mut c,
            "ann",
            &off,
            &LIMITS,
            WaitReason::Queued,
            "ann-laptop",
            3,
        )
        .unwrap();
        let rules_json = |r: &AutoApproveRules| serde_json::to_value(r).unwrap();
        assert_eq!(
            policy_changes(&c, "ann").unwrap(),
            [
                PolicyChange {
                    kind: PolicyKind::Rules,
                    old: rules_json(&off),
                    new: rules_json(&size),
                    actor: "ann-phone".into(),
                    newly_approved: vec![fingerprint_hex(&FP_A)],
                    at_unix: 2,
                },
                PolicyChange {
                    kind: PolicyKind::Rules,
                    old: rules_json(&size),
                    new: rules_json(&off),
                    actor: "ann-laptop".into(),
                    newly_approved: vec![],
                    at_unix: 3,
                },
            ]
        );
        // Another account's changes are its own.
        assert!(policy_changes(&c, "bob").unwrap().is_empty());
        let serialized = serde_json::to_value(&policy_changes(&c, "ann").unwrap()[1]).unwrap();
        assert_eq!(serialized["kind"], "rules");
        assert_eq!(serialized["actor"], "ann-laptop");
    }

    #[test]
    fn address_book_changes_are_recorded_as_stored() {
        let mut c = db();
        let r = AutoApproveRules {
            sender_in_auto_approve_group: true,
            ..Default::default()
        };
        set_rules(&mut c, "ann", &r, &LIMITS, WaitReason::Queued, "ann", 1).unwrap();
        register(
            &mut c,
            "ann",
            &FP_A,
            &notice("frank@example.test", 5_000),
            &LIMITS,
            WaitReason::Queued,
            2,
        )
        .unwrap();
        // A duplicate address is stored once, flagged if either copy is.
        let book = [
            AddressBookEntry {
                address: "zed@example.test".into(),
                auto_approve: false,
            },
            AddressBookEntry {
                address: "frank@example.test".into(),
                auto_approve: false,
            },
            AddressBookEntry {
                address: "frank@example.test".into(),
                auto_approve: true,
            },
        ];
        set_address_book(
            &mut c,
            "ann",
            &book,
            &LIMITS,
            WaitReason::Queued,
            "ann-phone",
            3,
        )
        .unwrap();
        set_address_book(
            &mut c,
            "ann",
            &[],
            &LIMITS,
            WaitReason::Queued,
            "ann-phone",
            4,
        )
        .unwrap();
        let changes = policy_changes(&c, "ann").unwrap();
        assert_eq!(changes.len(), 3);
        assert_eq!(changes[0].kind, PolicyKind::Rules);
        let stored = serde_json::json!([
            {"address": "frank@example.test", "auto_approve": true},
            {"address": "zed@example.test", "auto_approve": false}
        ]);
        assert_eq!(changes[1].kind, PolicyKind::AddressBook);
        assert_eq!(changes[1].old, serde_json::json!([]));
        assert_eq!(changes[1].new, stored);
        assert_eq!(changes[1].newly_approved, [fingerprint_hex(&FP_A)]);
        assert_eq!(changes[1].actor, "ann-phone");
        assert_eq!(changes[2].old, stored);
        assert_eq!(changes[2].new, serde_json::json!([]));
        assert!(changes[2].newly_approved.is_empty());
    }

    /// A rule change that fails (here on a corrupt item) records nothing:
    /// the change and its record share one transaction.
    #[test]
    fn a_failed_rule_change_records_nothing() {
        let mut c = db();
        c.execute(
            "INSERT INTO delivery_approval_items (account_id, fingerprint, record_json) \
             VALUES ('ann', ?1, 'not json')",
            params![fingerprint_hex(&FP_A)],
        )
        .unwrap();
        let size = AutoApproveRules {
            message_under_size_limit: true,
            ..Default::default()
        };
        assert!(matches!(
            set_rules(&mut c, "ann", &size, &LIMITS, WaitReason::Queued, "ann", 1),
            Err(ApprovalError::Corrupt(_))
        ));
        assert!(matches!(
            set_address_book(&mut c, "ann", &[], &LIMITS, WaitReason::Queued, "ann", 1),
            Err(ApprovalError::Corrupt(_))
        ));
        assert!(policy_changes(&c, "ann").unwrap().is_empty());
        assert_eq!(rules(&c, "ann").unwrap(), AutoApproveRules::default());
    }

    /// Station #578: stored rules that no longer decode are audited as
    /// unreadable (decode error, length and SHA-256 of the stored text) and
    /// a valid update replaces them, instead of failing as corrupt.
    #[test]
    fn unreadable_rules_are_audited_and_replaced() {
        let mut c = db();
        let bad = "{\"sender_in_address_book\": \"yes\"";
        c.execute(
            "INSERT INTO delivery_approval_rules (account_id, rules_json) VALUES ('ann', ?1)",
            params![bad],
        )
        .unwrap();
        assert!(matches!(rules(&c, "ann"), Err(ApprovalError::Corrupt(_))));
        let size = AutoApproveRules {
            message_under_size_limit: true,
            ..Default::default()
        };
        set_rules(&mut c, "ann", &size, &LIMITS, WaitReason::Queued, "ann", 7).unwrap();
        assert_eq!(rules(&c, "ann").unwrap(), size);
        let changes = policy_changes(&c, "ann").unwrap();
        assert_eq!(changes.len(), 1);
        let old = &changes[0].old;
        assert!(
            old["unreadable"].as_str().is_some_and(|e| !e.is_empty()),
            "{old}"
        );
        assert_eq!(old["bytes"], bad.len());
        // Known vector: SHA-256 of the empty string.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(old["sha256"], sha256_hex(bad.as_bytes()));
        assert_eq!(changes[0].new, serde_json::to_value(size).unwrap());
        assert_eq!(changes[0].actor, "ann");
        // Readable rules are still audited as the rules themselves.
        set_rules(
            &mut c,
            "ann",
            &AutoApproveRules::default(),
            &LIMITS,
            WaitReason::Queued,
            "ann",
            8,
        )
        .unwrap();
        assert_eq!(
            policy_changes(&c, "ann").unwrap()[1].old,
            serde_json::to_value(size).unwrap()
        );
    }

    #[test]
    fn an_unreadable_policy_change_is_corrupt() {
        let c = db();
        c.execute(
            "INSERT INTO delivery_approval_policy_evidence \
             (account_id, kind, old_json, new_json, actor, newly_approved_json, at_unix) \
             VALUES ('ann', 'rules', '{}', 'not json', 'ann', '[]', 1)",
            [],
        )
        .unwrap();
        assert!(matches!(
            policy_changes(&c, "ann"),
            Err(ApprovalError::Corrupt(_))
        ));
    }

    /// #317: the store approves for the user only a pending item. A second
    /// user approval, or one of a rule-approved item, writes nothing and
    /// keeps the wait reason.
    #[test]
    fn user_approval_only_from_notice_received() {
        let mut c = db();
        register(
            &mut c,
            "ann",
            &FP_A,
            &notice("x@y.test", 10),
            &LIMITS,
            WaitReason::Queued,
            1,
        )
        .unwrap();
        user_approve(&mut c, "ann", &FP_A, WaitReason::StationQuota, "ann", 2).unwrap();
        let before = (
            item(&c, "ann", &FP_A).unwrap(),
            evidence(&c, "ann", &FP_A).unwrap(),
        );
        match user_approve(&mut c, "ann", &FP_A, WaitReason::Queued, "ann", 3) {
            Err(ApprovalError::Transition(t)) => {
                assert_eq!((t.from, t.to), ("approved", "approved"))
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            before,
            (
                item(&c, "ann", &FP_A).unwrap(),
                evidence(&c, "ann", &FP_A).unwrap()
            )
        );

        let size = AutoApproveRules {
            message_under_size_limit: true,
            ..Default::default()
        };
        set_rules(&mut c, "ann", &size, &LIMITS, WaitReason::Queued, "ann", 4).unwrap();
        register(
            &mut c,
            "ann",
            &FP_B,
            &notice("x@y.test", 20),
            &LIMITS,
            WaitReason::Queued,
            5,
        )
        .unwrap();
        assert!(matches!(
            user_approve(&mut c, "ann", &FP_B, WaitReason::Queued, "ann", 6),
            Err(ApprovalError::Transition(_))
        ));
        assert_eq!(names(&c, "ann", &FP_B), ["notice_received", "approved"]);
        assert_trail_matches(&c, "ann", &FP_A);
        assert_trail_matches(&c, "ann", &FP_B);
    }

    #[test]
    fn address_book_change_reevaluates() {
        let mut c = db();
        let r = AutoApproveRules {
            sender_in_auto_approve_group: true,
            ..Default::default()
        };
        set_rules(&mut c, "ann", &r, &LIMITS, WaitReason::Queued, "ann", 1).unwrap();
        register(
            &mut c,
            "ann",
            &FP_A,
            &notice("frank@example.test", 5_000),
            &LIMITS,
            WaitReason::Queued,
            2,
        )
        .unwrap();
        let plain = [AddressBookEntry {
            address: "frank@example.test".into(),
            auto_approve: false,
        }];
        assert!(
            set_address_book(&mut c, "ann", &plain, &LIMITS, WaitReason::Queued, "ann", 3)
                .unwrap()
                .is_empty()
        );
        let flagged = [AddressBookEntry {
            address: "frank@Example.Test".into(),
            auto_approve: true,
        }];
        let newly = set_address_book(
            &mut c,
            "ann",
            &flagged,
            &LIMITS,
            WaitReason::Queued,
            "ann",
            4,
        )
        .unwrap();
        assert_eq!(newly, vec![FP_A]);
        // Another account's book does not approve ann's items.
        assert_eq!(rules(&c, "bob").unwrap(), AutoApproveRules::default());
    }

    /// Station #358: progress from the first stored byte, a resume only
    /// moves forward, completion once on CUSTODY 0, with times; declined,
    /// pending and other accounts' records are untouched.
    #[test]
    fn transit_records_progress_and_one_completion() {
        let mut c = db();
        for (account, fp) in [("ann", FP_A), ("bob", FP_A), ("ann", FP_B)] {
            register(
                &mut c,
                account,
                &fp,
                &notice("x@y.test", 10),
                &LIMITS,
                WaitReason::Queued,
                1,
            )
            .unwrap();
        }
        user_approve(&mut c, "ann", &FP_A, WaitReason::Queued, "ann", 2).unwrap();
        user_decline(&mut c, "bob", &FP_A, "bob", 2).unwrap();
        // ann's FP_B stays pending.

        // Nothing held yet: nothing changes.
        assert_eq!(record_transit(&mut c, &FP_A, 0, None, 3).unwrap(), 0);
        // First stored bytes: downloading, for the approved record only.
        assert_eq!(record_transit(&mut c, &FP_A, 4, None, 10).unwrap(), 1);
        assert_eq!(
            item(&c, "ann", &FP_A).unwrap().state(),
            ItemState::DownloadInProgress {
                by: ApprovedBy::User,
                bytes_received: 4,
                total_bytes: 10
            }
        );
        // The same count again (a session that moved nothing) or less adds
        // nothing; a resume moves it forward.
        assert_eq!(record_transit(&mut c, &FP_A, 4, None, 11).unwrap(), 0);
        assert_eq!(record_transit(&mut c, &FP_A, 2, None, 12).unwrap(), 0);
        assert_eq!(record_transit(&mut c, &FP_A, 7, None, 20).unwrap(), 1);
        // CUSTODY 0: progress at the full size, then downloaded.
        assert_eq!(record_transit(&mut c, &FP_A, 0, Some(10), 30).unwrap(), 1);
        assert_eq!(
            item(&c, "ann", &FP_A).unwrap().state(),
            ItemState::Downloaded {
                by: ApprovedBy::User,
                total_bytes: 10
            }
        );
        // A repeated custody slip adds no second completion.
        assert_eq!(record_transit(&mut c, &FP_A, 10, Some(10), 40).unwrap(), 0);
        let trail = evidence(&c, "ann", &FP_A).unwrap();
        let steps: Vec<_> = trail
            .iter()
            .map(|e| (e.to_state.as_str(), e.at_unix))
            .collect();
        assert_eq!(
            steps,
            [
                ("notice_received", 1),
                ("approved", 2),
                ("download_in_progress", 10),
                ("download_in_progress", 20),
                ("download_in_progress", 30),
                ("downloaded", 30),
            ]
        );
        assert!(trail[2..].iter().all(|e| e.actor.is_none()));
        assert_trail_matches(&c, "ann", &FP_A);
        assert_eq!(names(&c, "bob", &FP_A), ["notice_received", "declined"]);
        assert_eq!(names(&c, "ann", &FP_B), ["notice_received"]);
        // Custody for an item no account approved changes nothing either.
        assert_eq!(record_transit(&mut c, &FP_B, 10, Some(10), 50).unwrap(), 0);
        assert_eq!(
            record_transit(&mut c, &[0x99; 16], 10, Some(10), 50).unwrap(),
            0
        );
    }

    /// An item stored whole in one session goes straight from approved to
    /// downloaded through one progress entry at its size.
    #[test]
    fn transit_completion_without_earlier_progress() {
        let mut c = db();
        register(
            &mut c,
            "ann",
            &FP_A,
            &notice("x@y.test", 10),
            &LIMITS,
            WaitReason::Queued,
            1,
        )
        .unwrap();
        user_approve(&mut c, "ann", &FP_A, WaitReason::Queued, "ann", 2).unwrap();
        assert_eq!(record_transit(&mut c, &FP_A, 0, Some(10), 5).unwrap(), 1);
        assert_eq!(
            names(&c, "ann", &FP_A),
            [
                "notice_received",
                "approved",
                "download_in_progress",
                "downloaded"
            ]
        );
    }

    /// Completion needs the notice's declared size to be the verified one:
    /// a notice of the same fingerprint with another size is not marked
    /// downloaded (it stays where it was), while a matching one is.
    #[test]
    fn transit_completion_needs_the_declared_size() {
        let mut c = db();
        for (account, size) in [("ann", 10), ("bob", 11)] {
            register(
                &mut c,
                account,
                &FP_A,
                &notice("x@y.test", size),
                &LIMITS,
                WaitReason::Queued,
                1,
            )
            .unwrap();
            user_approve(&mut c, account, &FP_A, WaitReason::Queued, account, 2).unwrap();
        }
        assert_eq!(record_transit(&mut c, &FP_A, 10, None, 3).unwrap(), 2);
        assert_eq!(record_transit(&mut c, &FP_A, 10, Some(10), 4).unwrap(), 1);
        assert_eq!(
            names(&c, "ann", &FP_A),
            [
                "notice_received",
                "approved",
                "download_in_progress",
                "downloaded"
            ]
        );
        assert_eq!(
            item(&c, "bob", &FP_A).unwrap().state(),
            ItemState::DownloadInProgress {
                by: ApprovedBy::User,
                bytes_received: 10,
                total_bytes: 11
            }
        );
        // Nor does a verified size the notice did not declare.
        assert_eq!(record_transit(&mut c, &FP_A, 12, Some(12), 5).unwrap(), 0);
        assert_eq!(
            names(&c, "bob", &FP_A),
            ["notice_received", "approved", "download_in_progress"]
        );
    }

    #[test]
    fn size_rules_never_match_without_a_limit() {
        let mut c = db();
        let r = AutoApproveRules {
            message_under_size_limit: true,
            attachments_under_size_limit: true,
            ..Default::default()
        };
        let unset = SizeLimits::default();
        set_rules(&mut c, "ann", &r, &unset, WaitReason::Queued, "ann", 1).unwrap();
        let n = Notice {
            sender: "x@y.test".into(),
            message_bytes: 1,
            attachment_bytes: vec![1],
        };
        let st = register(&mut c, "ann", &FP_A, &n, &unset, WaitReason::Queued, 2).unwrap();
        assert_eq!(st, ItemState::NoticeReceived);
        assert!(
            set_rules(&mut c, "ann", &r, &unset, WaitReason::Queued, "ann", 3)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn user_decisions_record_actor_and_illegal_ones_write_nothing() {
        let mut c = db();
        register(
            &mut c,
            "ann",
            &FP_A,
            &notice("x@y.test", 10),
            &LIMITS,
            WaitReason::Queued,
            1,
        )
        .unwrap();
        user_approve(
            &mut c,
            "ann",
            &FP_A,
            WaitReason::StationQuota,
            "ann-laptop",
            2,
        )
        .unwrap();
        let trail = evidence(&c, "ann", &FP_A).unwrap();
        assert_eq!(trail[1].approved_by.as_deref(), Some("user"));
        assert_eq!(trail[1].actor.as_deref(), Some("ann-laptop"));
        record_progress(&mut c, "ann", &FP_A, 4, 3).unwrap();
        let before = (
            item(&c, "ann", &FP_A).unwrap(),
            evidence(&c, "ann", &FP_A).unwrap(),
        );
        assert!(matches!(
            user_decline(&mut c, "ann", &FP_A, "ann-laptop", 4),
            Err(ApprovalError::Transition(_))
        ));
        assert!(matches!(
            record_progress(&mut c, "ann", &FP_A, 3, 4),
            Err(ApprovalError::Transition(_))
        ));
        assert_eq!(
            before,
            (
                item(&c, "ann", &FP_A).unwrap(),
                evidence(&c, "ann", &FP_A).unwrap()
            )
        );
        record_progress(&mut c, "ann", &FP_A, 10, 5).unwrap();
        record_downloaded(&mut c, "ann", &FP_A, 6).unwrap();
        assert_eq!(
            names(&c, "ann", &FP_A),
            [
                "notice_received",
                "approved",
                "download_in_progress",
                "download_in_progress",
                "downloaded"
            ]
        );
        assert_trail_matches(&c, "ann", &FP_A);
        assert!(matches!(
            user_approve(&mut c, "ann", &FP_B, WaitReason::Queued, "ann", 7),
            Err(ApprovalError::UnknownItem)
        ));
        assert!(evidence(&c, "ann", &FP_B).unwrap().is_empty());
    }

    #[test]
    fn wanted_only_when_approved_or_resuming_at_the_notice_size() {
        let mut c = db();
        assert!(!wanted(&c, &FP_A, 10).unwrap(), "unknown");
        register(
            &mut c,
            "ann",
            &FP_A,
            &notice("x@y.test", 10),
            &LIMITS,
            WaitReason::Queued,
            1,
        )
        .unwrap();
        assert!(!wanted(&c, &FP_A, 10).unwrap(), "waiting");
        user_approve(&mut c, "ann", &FP_A, WaitReason::Queued, "ann", 2).unwrap();
        assert!(wanted(&c, &FP_A, 10).unwrap());
        assert!(!wanted(&c, &FP_A, 11).unwrap(), "size mismatch");
        record_progress(&mut c, "ann", &FP_A, 5, 3).unwrap();
        assert!(wanted(&c, &FP_A, 10).unwrap(), "resume");
        record_progress(&mut c, "ann", &FP_A, 10, 4).unwrap();
        record_downloaded(&mut c, "ann", &FP_A, 5).unwrap();
        assert!(!wanted(&c, &FP_A, 10).unwrap(), "already downloaded");
        register(
            &mut c,
            "ann",
            &FP_B,
            &notice("x@y.test", 10),
            &LIMITS,
            WaitReason::Queued,
            6,
        )
        .unwrap();
        user_decline(&mut c, "ann", &FP_B, "ann", 7).unwrap();
        assert!(!wanted(&c, &FP_B, 10).unwrap(), "declined");
        // A second account's approval of the same item wants it.
        register(
            &mut c,
            "bob",
            &FP_B,
            &notice("x@y.test", 10),
            &LIMITS,
            WaitReason::Queued,
            8,
        )
        .unwrap();
        user_approve(&mut c, "bob", &FP_B, WaitReason::Queued, "bob", 9).unwrap();
        assert!(wanted(&c, &FP_B, 10).unwrap());
    }

    #[test]
    fn corrupt_rows_and_missing_tables_fail_closed() {
        let mut c = db();
        register(
            &mut c,
            "ann",
            &FP_A,
            &notice("x@y.test", 10),
            &LIMITS,
            WaitReason::Queued,
            1,
        )
        .unwrap();
        user_approve(&mut c, "ann", &FP_A, WaitReason::Queued, "ann", 2).unwrap();
        c.execute("UPDATE delivery_approval_items SET record_json = '{'", [])
            .unwrap();
        assert!(matches!(
            wanted(&c, &FP_A, 10),
            Err(ApprovalError::Corrupt(_))
        ));
        assert!(matches!(
            item(&c, "ann", &FP_A),
            Err(ApprovalError::Corrupt(_))
        ));
        // Valid JSON, but a history that is empty or skips notice_received.
        let n = r#""notice":{"sender":"x@y.test","message_bytes":10,"attachment_bytes":[]}"#;
        let approved = r#"{"state":"approved","by":{"by":"user"},"waiting":"queued"}"#;
        for bad in [
            format!("{{{n},\"history\":[]}}"),
            format!("{{{n},\"history\":[{approved}]}}"),
        ] {
            c.execute(
                "UPDATE delivery_approval_items SET record_json = ?1",
                [&bad],
            )
            .unwrap();
            assert!(
                matches!(wanted(&c, &FP_A, 10), Err(ApprovalError::Corrupt(_))),
                "{bad}"
            );
        }
        let select = super::super::select::ApprovalSelect::new(c);
        let entry = OfferEntry {
            fp: FP_A,
            size: 10,
            band: 1,
            flags: 0,
        };
        assert!(!select.wants(&entry));
        let bare = super::super::select::ApprovalSelect::new(Connection::open_in_memory().unwrap());
        assert!(!bare.wants(&entry), "no tables");
    }

    #[test]
    fn fingerprint_text_round_trips() {
        let fp: Fingerprint = core::array::from_fn(|i| i as u8 * 17);
        let hex = fingerprint_hex(&fp);
        assert_eq!(parse_fingerprint(&hex), Some(fp));
        assert_eq!(parse_fingerprint(&hex.to_uppercase()), Some(fp));
        assert_eq!(parse_fingerprint(&hex[1..]), None);
        assert_eq!(parse_fingerprint(&format!("{}g", &hex[1..])), None);
        assert_eq!(parse_fingerprint("+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1"), None);
    }

    #[test]
    fn rule_names_match_their_serde_form() {
        for r in [
            ApprovalRule::SenderInAddressBook,
            ApprovalRule::SenderInAutoApproveGroup,
            ApprovalRule::MessageUnderSizeLimit,
            ApprovalRule::AttachmentsUnderSizeLimit,
        ] {
            assert_eq!(serde_json::to_value(r).unwrap(), rule_name(r));
        }
    }

    #[test]
    fn a_history_with_an_illegal_step_is_corrupt() {
        let n = r#""notice":{"sender":"x@y.test","message_bytes":10,"attachment_bytes":[]}"#;
        let skipped = format!(
            r#"{{{n},"history":[{{"state":"notice_received"}},{{"state":"downloaded","by":{{"by":"user"}},"total_bytes":10}}]}}"#
        );
        assert!(matches!(
            parse_record(&skipped),
            Err(ApprovalError::Corrupt(_))
        ));
        let legal = format!(
            r#"{{{n},"history":[{{"state":"notice_received"}},{{"state":"approved","by":{{"by":"user"}},"waiting":"queued"}}]}}"#
        );
        assert!(parse_record(&legal).is_ok());
    }

    #[test]
    fn one_corrupt_item_fails_account_wide_calls_and_writes_nothing() {
        let mut c = db();
        register(
            &mut c,
            "ann",
            &FP_A,
            &notice("x@y.test", 10),
            &LIMITS,
            WaitReason::Queued,
            1,
        )
        .unwrap();
        register(
            &mut c,
            "ann",
            &FP_B,
            &notice("x@y.test", 20),
            &LIMITS,
            WaitReason::Queued,
            1,
        )
        .unwrap();
        c.execute(
            "UPDATE delivery_approval_items SET record_json = '{' WHERE fingerprint = ?1",
            [fingerprint_hex(&FP_B)],
        )
        .unwrap();
        let r = AutoApproveRules {
            message_under_size_limit: true,
            ..Default::default()
        };
        assert!(matches!(
            set_rules(&mut c, "ann", &r, &LIMITS, WaitReason::Queued, "ann", 2),
            Err(ApprovalError::Corrupt(_))
        ));
        assert!(matches!(items(&c, "ann"), Err(ApprovalError::Corrupt(_))));
        // Rolled back: rules unchanged and FP_A still waiting.
        assert_eq!(rules(&c, "ann").unwrap(), AutoApproveRules::default());
        assert_eq!(
            item(&c, "ann", &FP_A).unwrap().state(),
            ItemState::NoticeReceived
        );
        assert_eq!(names(&c, "ann", &FP_A), ["notice_received"]);
    }

    /// Roslin B1: a write that lands from another connection while a call
    /// is waiting must not fail it with a stale-snapshot `database is
    /// locked`; IMMEDIATE transactions wait at BEGIN instead.
    #[test]
    fn a_concurrent_writer_does_not_fail_a_decision() {
        let dir = std::env::temp_dir().join(format!(
            "oceanmail-approval-busy-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("station.sqlite3");
        let open = || {
            let c = Connection::open(&path).unwrap();
            c.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
            c.pragma_update(None, "journal_mode", "wal").unwrap();
            c
        };
        let mut first = open();
        initialize(&first).unwrap();
        register(
            &mut first,
            "ann",
            &FP_A,
            &notice("x@y.test", 10),
            &LIMITS,
            WaitReason::Queued,
            1,
        )
        .unwrap();
        let mut second = open();
        let tx = second
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        tx.execute(
            "INSERT INTO delivery_approval_rules (account_id, rules_json) VALUES ('bob', '{}')",
            [],
        )
        .unwrap();
        let waiter = std::thread::spawn(move || {
            user_approve(&mut first, "ann", &FP_A, WaitReason::Queued, "ann", 2)
        });
        std::thread::sleep(std::time::Duration::from_millis(300));
        tx.commit().unwrap();
        let result = waiter.join().unwrap();
        assert!(
            matches!(result, Ok(ItemState::Approved { .. })),
            "{result:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
