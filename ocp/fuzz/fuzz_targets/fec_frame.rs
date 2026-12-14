// SPDX-License-Identifier: AGPL-3.0-only
//! OCP 0.3 broadcast FEC shard frame parser (station #372, ocp-draft §10.4
//! rules 1 to 5), with a re-encode round trip, then the frame into a fresh
//! receiver. Fuzzing the decoder itself is station #383.
#![no_main]

use libfuzzer_sys::fuzz_target;
use oceanmail_ocp::fec::{parse_frame, Receiver, BROADCAST_ITEM_MAX_BAND0};

fuzz_target!(|data: &[u8]| {
    if let Ok(shard) = parse_frame(data) {
        assert_eq!(shard.encode(), data);
    }
    let mut rx = Receiver::new(BROADCAST_ITEM_MAX_BAND0, 4);
    let _ = rx.ingest(data);
});
