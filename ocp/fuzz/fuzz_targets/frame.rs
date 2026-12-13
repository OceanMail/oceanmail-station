// SPDX-License-Identifier: AGPL-3.0-only
//! Frame reader plus every body decoder (station #119). Any input must be
//! read without a panic or an allocation past `MAX_BODY`, and every body
//! must decode or be refused cleanly.
#![no_main]

use libfuzzer_sys::fuzz_target;
use oceanmail_ocp::wire::{self, Hello, MAX_BODY};
use oceanmail_ocp_fuzz::{frames, runtime};

fuzz_target!(|data: &[u8]| {
    let (frames, _err) = runtime().block_on(frames(data));
    for (_t, body) in &frames {
        assert!(body.len() <= MAX_BODY);
        let _ = Hello::decode(body);
        let _ = wire::decode_offer(body);
        let _ = wire::decode_want(body);
        let _ = wire::decode_item(body);
        let _ = wire::decode_custody(body);
        let _ = wire::decode_progress(body);
        let _ = wire::decode_error(body);
    }
});
