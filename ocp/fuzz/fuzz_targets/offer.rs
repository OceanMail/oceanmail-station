// SPDX-License-Identifier: AGPL-3.0-only
//! OFFER body decoder (station #119), with a re-encode round trip.
#![no_main]

use libfuzzer_sys::fuzz_target;
use oceanmail_ocp::wire::{decode_offer, encode_offer};
use oceanmail_ocp_fuzz::body_of;

fuzz_target!(|data: &[u8]| {
    if let Ok(items) = decode_offer(data) {
        let again = encode_offer(&items);
        assert_eq!(decode_offer(body_of(&again)).as_ref(), Ok(&items));
    }
});
