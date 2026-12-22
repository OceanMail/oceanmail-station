// SPDX-License-Identifier: AGPL-3.0-only
//! `message_head`, the bounded header decode that custody records use for a
//! Message-ID (station #665, #710). It reads every received item, so a
//! hostile one must not crash the Station.
//!
//! Input: four bytes, a little-endian `u32`, give the cap
//! (`% (MAX_HEAD_BYTES + 1)`, so 0 to `MAX_HEAD_BYTES` inclusive); the rest is
//! the mail item. Checks:
//! - no panic;
//! - a version 2 `Ok` head is never longer than the cap;
//! - an item whose envelope `parse_mail_item` refuses is refused here too
//!   (both read the same envelope; for version 2, `parse_mail_item` can also
//!   refuse the xz stream after the header, which `message_head` never reads);
//! - when `parse_mail_item` accepts the item, the head is the message up to
//!   and including its first empty line when that ends within the cap, or
//!   the whole message when it has none and fits. A version 1 message is
//!   never cut by the cap (it is borrowed, not decoded).
#![no_main]

use libfuzzer_sys::fuzz_target;
use oceanmail_ocp::mail_item::{
    message_head, parse_mail_item, MailItemError, MAIL_MAGIC, MAIL_MAGIC_XZ, MAX_HEAD_BYTES,
};

/// End (exclusive) of the first empty line of `msg` (one that is empty once
/// a trailing CR is dropped), if a whole one is there. Written out again
/// here so the target does not test the library against itself.
fn header_end(msg: &[u8]) -> Option<usize> {
    let mut start = 0;
    for (i, &b) in msg.iter().enumerate() {
        if b == b'\n' {
            let line = &msg[start..i];
            if line.is_empty() || line == b"\r" {
                return Some(i + 1);
            }
            start = i + 1;
        }
    }
    None
}

fuzz_target!(|data: &[u8]| {
    let [a, b, c, d, item @ ..] = data else {
        return;
    };
    let cap = u32::from_le_bytes([*a, *b, *c, *d]) as usize % (MAX_HEAD_BYTES + 1);
    let v1 = item.starts_with(format!("{MAIL_MAGIC}\n").as_bytes());
    let v2 = item.starts_with(format!("{MAIL_MAGIC_XZ}\n").as_bytes());
    let head = message_head(item, cap);
    if let (true, Ok(h)) = (v2, &head) {
        assert!(
            h.len() <= cap,
            "a version 2 head of {} bytes, cap {cap}",
            h.len()
        );
    }
    let parsed = parse_mail_item(item);
    match (&parsed, &head) {
        // Retry is an allocation failure: it says nothing about the item.
        (_, Err(MailItemError::Retry(_))) | (Err(MailItemError::Retry(_)), _) => {}
        (Err(_), Ok(_)) => assert!(v2, "message_head took an envelope parse_mail_item refuses"),
        (Ok((_, _, msg)), _) => match header_end(msg) {
            Some(end) if v1 || end <= cap => {
                assert_eq!(head.as_deref().ok(), Some(&msg[..end]), "head, cap {cap}");
            }
            None if v1 || msg.len() <= cap => {
                assert_eq!(
                    head.as_deref().ok(),
                    Some(&msg[..]),
                    "whole message, cap {cap}"
                );
            }
            // Past the cap: a version 2 head is refused.
            _ => assert!(
                head.is_err(),
                "a version 2 header past cap {cap} was accepted"
            ),
        },
        (Err(_), Err(_)) => {}
    }
});
