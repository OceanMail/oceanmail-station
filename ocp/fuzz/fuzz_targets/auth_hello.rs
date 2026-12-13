// SPDX-License-Identifier: AGPL-3.0-only
//! OCP 0.3 HELLO extension decoder (station #335): key id, ephemeral key
//! and handshake tag after the 0.2 fields. Any body must decode or be
//! refused cleanly, and a decoded extension re-encodes to a HELLO that
//! decodes to the same values.
#![no_main]

use libfuzzer_sys::fuzz_target;
use oceanmail_ocp::wire::{Hello, HelloAuth};
use oceanmail_ocp_fuzz::body_of;

fuzz_target!(|data: &[u8]| {
    let ext = HelloAuth::decode(data);
    let (Ok(hello), Ok(Some(ext))) = (Hello::decode(data), ext) else {
        return;
    };
    let hashed = HelloAuth::hashed(&hello, &ext.key_id);
    let again = HelloAuth::encode(&hashed, &ext.ephemeral, &ext.tag);
    let body = body_of(&again);
    assert_eq!(Hello::decode(body).as_ref(), Ok(&hello));
    assert_eq!(HelloAuth::decode(body), Ok(Some(ext)));
});
