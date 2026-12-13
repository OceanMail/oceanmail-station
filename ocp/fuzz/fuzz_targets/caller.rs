// SPDX-License-Identifier: AGPL-3.0-only
//! A caller session fed the fuzz input as everything the responder sends
//! (station #119). It must end without a panic, whatever the bytes, and
//! must never report custody for an item it does not hold complete.
#![no_main]

use libfuzzer_sys::fuzz_target;
use oceanmail_ocp::session::{call_exchange, CallerConfig, Inbox, LinkSignals};
use oceanmail_ocp_fuzz::{assert_custody_only_for_complete, fresh_store, outbound, runtime};

fuzz_target!(|data: &[u8]| {
    let store = fresh_store();
    let cfg = CallerConfig::new("N2", 1, false);
    let items = outbound();
    let mut out = Vec::new();
    let rep = runtime()
        .block_on(call_exchange(
            &cfg,
            &items,
            Some(Inbox::all(&store)),
            LinkSignals::default(),
            data,
            &mut out,
        ))
        .expect("the item is in the session band");
    assert_custody_only_for_complete(&store, &rep.custody_given);
});
