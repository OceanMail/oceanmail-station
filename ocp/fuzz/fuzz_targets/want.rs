// SPDX-License-Identifier: AGPL-3.0-only
//! WANT body decoder (station #119), with a re-encode round trip.
#![no_main]

use libfuzzer_sys::fuzz_target;
use oceanmail_ocp::wire::{decode_want, encode_want};
use oceanmail_ocp_fuzz::body_of;

fuzz_target!(|data: &[u8]| {
    if let Ok(wants) = decode_want(data) {
        let again = encode_want(&wants);
        assert_eq!(decode_want(body_of(&again)).as_ref(), Ok(&wants));
    }
});
