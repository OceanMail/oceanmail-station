// SPDX-License-Identifier: AGPL-3.0-only
//! HELLO body decoder (station #119). A decoded HELLO re-encodes to one
//! that decodes to the same value.
#![no_main]

use libfuzzer_sys::fuzz_target;
use oceanmail_ocp::wire::Hello;
use oceanmail_ocp_fuzz::body_of;

fuzz_target!(|data: &[u8]| {
    if let Ok(h) = Hello::decode(data) {
        let again = h.encode();
        assert_eq!(Hello::decode(body_of(&again)).as_ref(), Ok(&h));
    }
});
