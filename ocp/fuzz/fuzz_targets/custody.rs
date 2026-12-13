// SPDX-License-Identifier: AGPL-3.0-only
//! CUSTODY body decoder (station #119), with a re-encode round trip.
#![no_main]

use libfuzzer_sys::fuzz_target;
use oceanmail_ocp::wire::{decode_custody, encode_custody};
use oceanmail_ocp_fuzz::body_of;

fuzz_target!(|data: &[u8]| {
    if let Ok(records) = decode_custody(data) {
        let again = encode_custody(&records);
        assert_eq!(decode_custody(body_of(&again)).as_ref(), Ok(&records));
    }
});
