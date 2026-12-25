// SPDX-License-Identifier: AGPL-3.0-only
//! The OMail object 0.1.0 decoder (station #656). It will read every object
//! a Station receives, so a hostile one must not crash it.
//!
//! Input: the object bytes. Checks:
//! - no panic, and a huge declared length or count is refused before
//!   anything is reserved from it;
//! - an accepted object encodes back to exactly the input bytes (the decode
//!   is strict: only canonical CBOR that `encode` writes is accepted);
//! - an accepted body decompresses under a small cap to an `Ok` no longer
//!   than the cap, or to a named error.
#![no_main]

use libfuzzer_sys::fuzz_target;
use oceanmail_ocp::omail::{decode, encode, OmailError};

/// Small, so a stream that claims a huge message costs little.
const CAP: usize = 64 * 1024;

fuzz_target!(|data: &[u8]| {
    let Ok(obj) = decode(data) else {
        return;
    };
    let again = encode(&obj).expect("an accepted object encodes");
    assert_eq!(again, data, "decode accepted bytes encode does not write");
    match obj.inner.message_upto(CAP) {
        Ok(m) => assert!(m.len() <= CAP, "{} bytes over cap {CAP}", m.len()),
        Err(OmailError::BodyTooLarge(c)) => assert_eq!(c, CAP),
        Err(OmailError::BadBody(_) | OmailError::NoMemory) => {}
        Err(e) => panic!("unexpected body error {e}"),
    }
});
