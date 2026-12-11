//! ADR-016 sections 4-5: the recipient side of boat-to-boat pull delivery.
//!
//! A sending Station delivers a small **notice** first; content moves only
//! after the recipient's Station approves it. This module holds the two pieces
//! of that decision that need no cryptographic choice:
//!
//! * [`evaluate`]: the per-user auto-approve rules (four checkboxes, all off
//!   by default; any checked rule that matches approves). Evaluated on the
//!   recipient's own Station so approval works offline.
//! * [`ItemState`] / [`ItemRecord`]: the per-item states the owner listed
//!   (notice received; approved and scheduled, with the reason it waits;
//!   download in progress with bytes; downloaded; declined). Each state is
//!   evidence: it is entered only from the state before it, by its own
//!   recorder, never inferred from a later one.
//!
//! [`store`] keeps notices, records, rules and the evidence trail in the
//! Station state database; [`select`] turns it into the OCP selection
//! policy, so only approved items cross the grid (#169).
//!
//! Not here (ADR-016 leaves them open or to other work): the sealed-object
//! and notice wire formats, key records, signature checks, how the notice
//! reaches the Station, the size-limit values (hard-set network tuning "set
//! later from measurement"), and quota accounting itself. With no size limit
//! configured, the size rules never match: fail closed, never approve on an
//! unknown limit.

use serde::{Deserialize, Serialize};

pub mod api;
pub mod select;
pub mod store;

/// What the recipient's Station knows from a notice before any content moves.
/// Sizes are the sender's declaration in the notice; transit later carries
/// exactly the fingerprinted bytes, so a false declaration cannot enlarge
/// what was approved without failing the fingerprint check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    /// Envelope sender as the notice states it.
    pub sender: String,
    /// Whole sealed message size in bytes.
    pub message_bytes: u64,
    /// Size in bytes of each attachment (empty when there are none).
    pub attachment_bytes: Vec<u64>,
}

/// One entry of the recipient's address book, synced to their Station as part
/// of the working copy. The auto-approve group is a per-entry flag, not a
/// separate list (owner answer 1, 2026-12-05).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressBookEntry {
    pub address: String,
    #[serde(default)]
    pub auto_approve: bool,
}

/// The user's four checkboxes. All default to off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoApproveRules {
    #[serde(default)]
    pub sender_in_address_book: bool,
    #[serde(default)]
    pub sender_in_auto_approve_group: bool,
    #[serde(default)]
    pub message_under_size_limit: bool,
    #[serde(default)]
    pub attachments_under_size_limit: bool,
}

/// Network-wide hard-set limits, the same for every user. `None` means the
/// value has not been set; a size rule then never matches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SizeLimits {
    pub message_bytes: Option<u64>,
    pub attachment_bytes: Option<u64>,
}

/// Which rule approved a notice, recorded with the approval as evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalRule {
    SenderInAddressBook,
    SenderInAutoApproveGroup,
    MessageUnderSizeLimit,
    AttachmentsUnderSizeLimit,
}

/// Result of evaluating the rules. `Waiting` puts the notice in the user's
/// Available list until they approve or decline on a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "outcome", content = "rule")]
pub enum Evaluation {
    AutoApproved(ApprovalRule),
    Waiting,
}

/// Address comparison for address-book matching: the domain is
/// case-insensitive; the local part is compared exactly as written, so this
/// never merges two mailboxes a domain might treat as different. A sender
/// with no `@` or an empty part matches nothing.
fn same_address(a: &str, b: &str) -> bool {
    match (a.trim().rsplit_once('@'), b.trim().rsplit_once('@')) {
        (Some((la, da)), Some((lb, db))) => {
            !la.is_empty() && !da.is_empty() && la == lb && da.eq_ignore_ascii_case(db)
        }
        _ => false,
    }
}

/// Evaluate a notice against one user's rules. Rules are checked in a fixed
/// order and the first match is reported; any match approves. The sender
/// cannot influence this beyond the facts in the notice: nothing a sender
/// sends marks its own message approved.
pub fn evaluate(
    notice: &Notice,
    rules: &AutoApproveRules,
    address_book: &[AddressBookEntry],
    limits: &SizeLimits,
) -> Evaluation {
    let entry = address_book
        .iter()
        .find(|e| same_address(&e.address, &notice.sender));
    if rules.sender_in_address_book && entry.is_some() {
        return Evaluation::AutoApproved(ApprovalRule::SenderInAddressBook);
    }
    if rules.sender_in_auto_approve_group && entry.is_some_and(|e| e.auto_approve) {
        return Evaluation::AutoApproved(ApprovalRule::SenderInAutoApproveGroup);
    }
    if rules.message_under_size_limit {
        if let Some(limit) = limits.message_bytes {
            if notice.message_bytes < limit {
                return Evaluation::AutoApproved(ApprovalRule::MessageUnderSizeLimit);
            }
        }
    }
    // "Attachments under the size limit" matches only if every attachment is
    // under it. A message without attachments trivially satisfies that, but
    // matching it would make this checkbox approve arbitrarily large plain
    // messages, so it requires at least one attachment.
    if rules.attachments_under_size_limit && !notice.attachment_bytes.is_empty() {
        if let Some(limit) = limits.attachment_bytes {
            if notice.attachment_bytes.iter().all(|&b| b < limit) {
                return Evaluation::AutoApproved(ApprovalRule::AttachmentsUnderSizeLimit);
            }
        }
    }
    Evaluation::Waiting
}

/// Why an approved item is not downloading yet (owner answer 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitReason {
    UserQuota,
    StationQuota,
    NoLink,
    /// Approved and next in line; nothing is holding it.
    Queued,
}

/// How an item came to be approved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "by", content = "rule")]
pub enum ApprovedBy {
    User,
    Rule(ApprovalRule),
}

/// Per-item delivery state on the recipient's Station.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum ItemState {
    NoticeReceived,
    Approved {
        by: ApprovedBy,
        waiting: WaitReason,
    },
    DownloadInProgress {
        by: ApprovedBy,
        bytes_received: u64,
        total_bytes: u64,
    },
    Downloaded {
        by: ApprovedBy,
        total_bytes: u64,
    },
    Declined,
}

impl ItemState {
    pub fn name(&self) -> &'static str {
        match self {
            ItemState::NoticeReceived => "notice_received",
            ItemState::Approved { .. } => "approved",
            ItemState::DownloadInProgress { .. } => "download_in_progress",
            ItemState::Downloaded { .. } => "downloaded",
            ItemState::Declined => "declined",
        }
    }
}

/// A refused transition: the recorder asked for a state that does not follow
/// from the current one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransitionError {
    pub from: &'static str,
    pub to: &'static str,
}

impl std::fmt::Display for TransitionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "item state {} cannot move to {}", self.from, self.to)
    }
}

impl std::error::Error for TransitionError {}

/// One item's state plus the list of states it has been through, in order.
/// The history is the evidence trail; the current state is its last entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemRecord {
    pub notice: Notice,
    pub history: Vec<ItemState>,
}

impl ItemRecord {
    /// Recorder: a notice arrived.
    pub fn notice_received(notice: Notice) -> Self {
        ItemRecord {
            notice,
            history: vec![ItemState::NoticeReceived],
        }
    }

    pub fn state(&self) -> ItemState {
        *self
            .history
            .last()
            .expect("history starts with notice_received")
    }

    fn push(&mut self, next: ItemState) -> Result<(), TransitionError> {
        let current = self.state();
        if let ItemState::DownloadInProgress {
            bytes_received,
            total_bytes,
            ..
        } = next
        {
            // The transfer is the approved sealed message: its total is the
            // notice's size. A resume after a pause continues from the last
            // recorded progress and never goes back below it.
            let last = self.history.iter().rev().find_map(|s| match s {
                ItemState::DownloadInProgress { bytes_received, .. } => Some(*bytes_received),
                _ => None,
            });
            if total_bytes != self.notice.message_bytes
                || last.is_some_and(|r0| bytes_received < r0)
            {
                return Err(TransitionError {
                    from: current.name(),
                    to: next.name(),
                });
            }
        }
        let ok = match (current, next) {
            (ItemState::NoticeReceived, ItemState::Approved { .. }) => true,
            (ItemState::NoticeReceived, ItemState::Declined) => true,
            // The user may withdraw an approval while the item still waits;
            // once bytes are moving, the transfer finishes or resumes.
            // Withdrawing an approval is allowed only before any bytes moved;
            // a paused transfer (back in Approved after waiting()) resumes.
            (ItemState::Approved { .. }, ItemState::Declined) => !self
                .history
                .iter()
                .any(|s| matches!(s, ItemState::DownloadInProgress { .. })),
            // The reason an approved item waits can change (quota freed, link
            // lost); the approval itself cannot.
            (ItemState::Approved { by: a, .. }, ItemState::Approved { by: b, .. }) => a == b,
            (
                ItemState::Approved { by: a, .. },
                ItemState::DownloadInProgress {
                    by: b,
                    bytes_received,
                    total_bytes,
                },
            ) => a == b && bytes_received <= total_bytes,
            // Progress only moves forward; an interrupted download resumes by
            // byte range (ADR-014) and may fall back to waiting.
            (
                ItemState::DownloadInProgress {
                    by: a,
                    bytes_received: r0,
                    total_bytes: t0,
                },
                ItemState::DownloadInProgress {
                    by: b,
                    bytes_received: r1,
                    total_bytes: t1,
                },
            ) => a == b && t0 == t1 && r1 >= r0 && r1 <= t1,
            (ItemState::DownloadInProgress { by: a, .. }, ItemState::Approved { by: b, .. }) => {
                a == b
            }
            (
                ItemState::DownloadInProgress {
                    by: a,
                    bytes_received,
                    total_bytes: t0,
                },
                ItemState::Downloaded { by: b, total_bytes },
            ) => a == b && t0 == total_bytes && bytes_received == total_bytes,
            _ => false,
        };
        if !ok {
            return Err(TransitionError {
                from: current.name(),
                to: next.name(),
            });
        }
        self.history.push(next);
        Ok(())
    }

    /// Recorder: the rules were evaluated when the notice arrived. A rule
    /// match approves (still subject to quota: `waiting` says why it waits);
    /// otherwise the item stays a notice in the Available list.
    pub fn apply_rules(
        &mut self,
        evaluation: Evaluation,
        waiting: WaitReason,
    ) -> Result<(), TransitionError> {
        match evaluation {
            Evaluation::AutoApproved(rule) => self.push(ItemState::Approved {
                by: ApprovedBy::Rule(rule),
                waiting,
            }),
            Evaluation::Waiting => Ok(()),
        }
    }

    /// Recorder: the user approved on a device.
    pub fn user_approved(&mut self, waiting: WaitReason) -> Result<(), TransitionError> {
        self.push(ItemState::Approved {
            by: ApprovedBy::User,
            waiting,
        })
    }

    /// Recorder: the user declined. The content is not transferred to this
    /// Station; the Server copy is unaffected (ADR-016 section 4).
    pub fn user_declined(&mut self) -> Result<(), TransitionError> {
        self.push(ItemState::Declined)
    }

    /// Recorder: the scheduler changed why an approved item waits.
    pub fn waiting(&mut self, reason: WaitReason) -> Result<(), TransitionError> {
        let by = self.approved_by().ok_or(TransitionError {
            from: self.state().name(),
            to: "approved",
        })?;
        self.push(ItemState::Approved {
            by,
            waiting: reason,
        })
    }

    /// Recorder: transit progress, bytes actually received and verified
    /// durable so far.
    pub fn progress(
        &mut self,
        bytes_received: u64,
        total_bytes: u64,
    ) -> Result<(), TransitionError> {
        let by = self.approved_by().ok_or(TransitionError {
            from: self.state().name(),
            to: "download_in_progress",
        })?;
        self.push(ItemState::DownloadInProgress {
            by,
            bytes_received,
            total_bytes,
        })
    }

    /// Recorder: every byte is held and the fingerprint verified.
    pub fn downloaded(&mut self) -> Result<(), TransitionError> {
        let (by, total) = match self.state() {
            ItemState::DownloadInProgress {
                by, total_bytes, ..
            } => (by, total_bytes),
            other => {
                return Err(TransitionError {
                    from: other.name(),
                    to: "downloaded",
                })
            }
        };
        self.push(ItemState::Downloaded {
            by,
            total_bytes: total,
        })
    }

    fn approved_by(&self) -> Option<ApprovedBy> {
        match self.state() {
            ItemState::Approved { by, .. } | ItemState::DownloadInProgress { by, .. } => Some(by),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice(sender: &str, message: u64, attachments: &[u64]) -> Notice {
        Notice {
            sender: sender.to_string(),
            message_bytes: message,
            attachment_bytes: attachments.to_vec(),
        }
    }

    fn book() -> Vec<AddressBookEntry> {
        vec![
            AddressBookEntry {
                address: "joe@Example.Test".into(),
                auto_approve: false,
            },
            AddressBookEntry {
                address: "frank@example.test".into(),
                auto_approve: true,
            },
        ]
    }

    const LIMITS: SizeLimits = SizeLimits {
        message_bytes: Some(10_000),
        attachment_bytes: Some(4_000),
    };

    #[test]
    fn all_rules_off_by_default_so_everything_waits() {
        let r = AutoApproveRules::default();
        assert_eq!(
            evaluate(&notice("frank@example.test", 1, &[]), &r, &book(), &LIMITS),
            Evaluation::Waiting
        );
    }

    #[test]
    fn address_book_rule_matches_case_insensitive_domain_only() {
        let r = AutoApproveRules {
            sender_in_address_book: true,
            ..Default::default()
        };
        assert_eq!(
            evaluate(
                &notice("joe@example.test", 50_000, &[]),
                &r,
                &book(),
                &LIMITS
            ),
            Evaluation::AutoApproved(ApprovalRule::SenderInAddressBook)
        );
        assert_eq!(
            evaluate(&notice("Joe@example.test", 1, &[]), &r, &book(), &LIMITS),
            Evaluation::Waiting
        );
        assert_eq!(
            evaluate(
                &notice("mallory@example.test", 1, &[]),
                &r,
                &book(),
                &LIMITS
            ),
            Evaluation::Waiting
        );
        assert_eq!(
            evaluate(&notice("joe", 1, &[]), &r, &book(), &LIMITS),
            Evaluation::Waiting
        );
        assert_eq!(
            evaluate(&notice("@example.test", 1, &[]), &r, &book(), &LIMITS),
            Evaluation::Waiting
        );
    }

    #[test]
    fn group_rule_needs_the_entry_flag() {
        let r = AutoApproveRules {
            sender_in_auto_approve_group: true,
            ..Default::default()
        };
        assert_eq!(
            evaluate(&notice("joe@example.test", 1, &[]), &r, &book(), &LIMITS),
            Evaluation::Waiting
        );
        assert_eq!(
            evaluate(&notice("frank@example.test", 1, &[]), &r, &book(), &LIMITS),
            Evaluation::AutoApproved(ApprovalRule::SenderInAutoApproveGroup)
        );
    }

    #[test]
    fn message_size_rule_is_strictly_under_and_fails_closed_without_limit() {
        let r = AutoApproveRules {
            message_under_size_limit: true,
            ..Default::default()
        };
        assert_eq!(
            evaluate(&notice("x@y.test", 9_999, &[]), &r, &[], &LIMITS),
            Evaluation::AutoApproved(ApprovalRule::MessageUnderSizeLimit)
        );
        assert_eq!(
            evaluate(&notice("x@y.test", 10_000, &[]), &r, &[], &LIMITS),
            Evaluation::Waiting
        );
        assert_eq!(
            evaluate(&notice("x@y.test", 1, &[]), &r, &[], &SizeLimits::default()),
            Evaluation::Waiting
        );
    }

    #[test]
    fn attachment_rule_needs_every_attachment_under_and_at_least_one() {
        let r = AutoApproveRules {
            attachments_under_size_limit: true,
            ..Default::default()
        };
        assert_eq!(
            evaluate(&notice("x@y.test", 99_999, &[10, 3_999]), &r, &[], &LIMITS),
            Evaluation::AutoApproved(ApprovalRule::AttachmentsUnderSizeLimit)
        );
        assert_eq!(
            evaluate(&notice("x@y.test", 1, &[10, 4_000]), &r, &[], &LIMITS),
            Evaluation::Waiting
        );
        assert_eq!(
            evaluate(&notice("x@y.test", 1, &[]), &r, &[], &LIMITS),
            Evaluation::Waiting
        );
        assert_eq!(
            evaluate(
                &notice("x@y.test", 1, &[1]),
                &r,
                &[],
                &SizeLimits::default()
            ),
            Evaluation::Waiting
        );
    }

    #[test]
    fn any_checked_rule_approves() {
        let r = AutoApproveRules {
            sender_in_address_book: true,
            message_under_size_limit: true,
            ..Default::default()
        };
        assert_eq!(
            evaluate(&notice("stranger@z.test", 100, &[]), &r, &book(), &LIMITS),
            Evaluation::AutoApproved(ApprovalRule::MessageUnderSizeLimit)
        );
    }

    #[test]
    fn full_rule_approved_path_records_every_state_in_order() {
        let n = notice("frank@example.test", 300, &[]);
        let rules = AutoApproveRules {
            sender_in_auto_approve_group: true,
            ..Default::default()
        };
        let mut item = ItemRecord::notice_received(n.clone());
        item.apply_rules(
            evaluate(&n, &rules, &book(), &LIMITS),
            WaitReason::UserQuota,
        )
        .unwrap();
        item.waiting(WaitReason::NoLink).unwrap();
        item.progress(100, 300).unwrap();
        item.waiting(WaitReason::NoLink).unwrap(); // link dropped mid-transfer
        item.progress(100, 300).unwrap(); // resumed from offset
        item.progress(300, 300).unwrap();
        item.downloaded().unwrap();
        let names: Vec<_> = item.history.iter().map(ItemState::name).collect();
        assert_eq!(
            names,
            [
                "notice_received",
                "approved",
                "approved",
                "download_in_progress",
                "approved",
                "download_in_progress",
                "download_in_progress",
                "downloaded"
            ]
        );
        assert!(matches!(
            item.state(),
            ItemState::Downloaded {
                by: ApprovedBy::Rule(ApprovalRule::SenderInAutoApproveGroup),
                total_bytes: 300
            }
        ));
    }

    #[test]
    fn notice_stays_a_notice_until_the_user_acts() {
        let n = notice("stranger@z.test", 300, &[]);
        let mut item = ItemRecord::notice_received(n.clone());
        item.apply_rules(
            evaluate(&n, &AutoApproveRules::default(), &[], &LIMITS),
            WaitReason::Queued,
        )
        .unwrap();
        assert_eq!(item.state(), ItemState::NoticeReceived);
        item.user_approved(WaitReason::StationQuota).unwrap();
        assert!(matches!(
            item.state(),
            ItemState::Approved {
                by: ApprovedBy::User,
                waiting: WaitReason::StationQuota
            }
        ));
    }

    #[test]
    fn no_state_is_skipped_or_inferred() {
        let mut item = ItemRecord::notice_received(notice("a@b.test", 10, &[]));
        // Cannot download, or report progress, before approval.
        assert!(item.progress(1, 10).is_err());
        assert!(item.downloaded().is_err());
        item.user_approved(WaitReason::Queued).unwrap();
        // Cannot jump to downloaded without transit.
        assert!(item.downloaded().is_err());
        item.progress(5, 10).unwrap();
        // Progress cannot go backwards, exceed the total, or change the total.
        assert!(item.progress(4, 10).is_err());
        assert!(item.progress(11, 10).is_err());
        assert!(item.progress(6, 12).is_err());
        // Downloaded only when every byte is in.
        assert!(item.downloaded().is_err());
        item.progress(10, 10).unwrap();
        item.downloaded().unwrap();
        // Terminal.
        assert!(item.user_declined().is_err());
        assert!(item.user_approved(WaitReason::Queued).is_err());
        assert!(item.waiting(WaitReason::Queued).is_err());
    }

    #[test]
    fn transfer_total_is_the_notice_size() {
        let mut item = ItemRecord::notice_received(notice("a@b.test", 300, &[]));
        item.user_approved(WaitReason::Queued).unwrap();
        // A total other than the approved notice's size is refused, so a
        // zero-byte "transfer" cannot complete a 300-byte notice.
        assert!(item.progress(0, 0).is_err());
        assert!(item.progress(0, 400).is_err());
        assert!(item.downloaded().is_err());
        item.progress(0, 300).unwrap();
    }

    #[test]
    fn a_pause_keeps_the_progress_floor() {
        let mut item = ItemRecord::notice_received(notice("a@b.test", 300, &[]));
        item.user_approved(WaitReason::Queued).unwrap();
        item.progress(100, 300).unwrap();
        item.waiting(WaitReason::NoLink).unwrap();
        // Resuming may not go back below the bytes already recorded, and
        // may not change the total.
        assert!(item.progress(0, 300).is_err());
        assert!(item.progress(100, 100).is_err());
        // a paused transfer cannot be declined: it resumes
        assert!(item.user_declined().is_err());
        item.progress(100, 300).unwrap();
        item.progress(300, 300).unwrap();
        item.downloaded().unwrap();
    }

    #[test]
    fn declined_is_terminal_and_not_once_bytes_move() {
        let mut item = ItemRecord::notice_received(notice("a@b.test", 10, &[]));
        item.user_declined().unwrap();
        assert!(item.user_approved(WaitReason::Queued).is_err());
        let mut waiting = ItemRecord::notice_received(notice("a@b.test", 10, &[]));
        waiting.user_approved(WaitReason::UserQuota).unwrap();
        waiting.user_declined().unwrap();
        let mut moving = ItemRecord::notice_received(notice("a@b.test", 10, &[]));
        moving.user_approved(WaitReason::Queued).unwrap();
        moving.progress(1, 10).unwrap();
        assert!(moving.user_declined().is_err());
    }

    #[test]
    fn states_serialize_for_the_api() {
        let s = serde_json::to_value(ItemState::Approved {
            by: ApprovedBy::Rule(ApprovalRule::MessageUnderSizeLimit),
            waiting: WaitReason::UserQuota,
        })
        .unwrap();
        assert_eq!(
            s,
            serde_json::json!({
                "state": "approved",
                "by": {"by": "rule", "rule": "message_under_size_limit"},
                "waiting": "user_quota"
            })
        );
    }
}
