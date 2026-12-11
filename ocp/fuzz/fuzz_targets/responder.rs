// SPDX-License-Identifier: AGPL-3.0-only
//! A responder session fed the fuzz input as everything the caller sends
//! (station #119). It must end without a panic, whatever the bytes, and
//! must never report custody for an item it does not hold complete.
#![no_main]

use libfuzzer_sys::fuzz_target;
use oceanmail_ocp::session::{respond_exchange, Inbox, LinkSignals, ResponderConfig};
use oceanmail_ocp_fuzz::{assert_custody_only_for_complete, fresh_store, outbound, runtime};

fuzz_target!(|data: &[u8]| {
    let store = fresh_store();
    let cfg = ResponderConfig::new("N1", 1, false);
    let outbound = outbound();
    let mut out = Vec::new();
    let rep = runtime().block_on(respond_exchange(
        &cfg,
        Inbox::all(&store),
        &outbound,
        LinkSignals::default(),
        data,
        &mut out,
    ));
    assert_custody_only_for_complete(&store, &rep.custody_given);
});
