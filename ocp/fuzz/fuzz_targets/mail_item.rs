// SPDX-License-Identifier: AGPL-3.0-only
//! OCEANMAIL-MAIL item parser, versions 1 and 2 (xz) (station #334, gate
//! OCP-8). A hostile item must not crash the Station, and a version 2 item
//! never decompresses past `MAX_MAIL_BYTES` (decompression bombs stay
//! bounded). The cap is on decompression only: a version 1 item carries its
//! message as it is, at any length (station #577). A parsed item rebuilt as version 1 parses to the same value,
//! and a reader that knows only version 1 agrees on version 1 items.
#![no_main]

use libfuzzer_sys::fuzz_target;
use oceanmail_ocp::mail_item::{
    mail_item, parse_mail_item, parse_mail_item_upto, MAIL_MAGIC, MAIL_MAGIC_XZ, MAX_MAIL_BYTES,
};

fuzz_target!(|data: &[u8]| {
    let Ok((sender, rcpts, msg)) = parse_mail_item(data) else {
        return;
    };
    if data.starts_with(format!("{MAIL_MAGIC_XZ}\n").as_bytes()) {
        assert!(
            msg.len() <= MAX_MAIL_BYTES,
            "decompressed past MAX_MAIL_BYTES"
        );
    }
    let v1 = mail_item(&sender, &rcpts, &msg);
    let (s2, r2, m2) = parse_mail_item(&v1).expect("a rebuilt version 1 item parses");
    assert_eq!((s2.as_str(), &r2, &*m2), (sender.as_str(), &rcpts, &*msg));
    if data.starts_with(format!("{MAIL_MAGIC}\n").as_bytes()) {
        let old = parse_mail_item_upto(data, 1).expect("a version 1 reader reads it too");
        assert_eq!((old.0, old.1, &*old.2), (sender, rcpts, &*msg));
    }
});
