// SPDX-License-Identifier: AGPL-3.0-only
//! OCP 0.3 sessions with lab link keys (station #335), so the handshake
//! and the tagged-message paths are reachable. The first input byte picks
//! the case, the rest is the peer's bytes:
//!
//! - 0: a responder fed the rest as everything the caller sends (HELLO
//!   extension, key lookup, handshake message 1);
//! - 1: a responder fed a real caller's first flight, which it accepts,
//!   then the rest: every later message is read with its 16-byte tag and
//!   must fail the tag check cleanly, never panic first;
//! - 2: a caller fed the rest as everything the responder sends (HELLO
//!   extension, handshake message 2, tagged messages).
//!
//! Every case must end without a panic or an allocation past the frame
//! limit, never report a peer authenticated on bytes that did not verify,
//! and never report custody for an item not held complete.
#![no_main]

use libfuzzer_sys::fuzz_target;
use oceanmail_ocp::session::{call_exchange, respond_exchange, Inbox, LinkSignals, PeerAuthStatus};
use oceanmail_ocp_fuzz::{
    assert_custody_only_for_complete, auth_configs, first_flight, fresh_store, outbound, runtime,
};

fuzz_target!(|data: &[u8]| {
    let Some((&case, rest)) = data.split_first() else {
        return;
    };
    let (ccfg, rcfg) = auth_configs();
    let store = fresh_store();
    let outbound = outbound();
    let mut out = Vec::new();
    match case % 3 {
        0 | 1 => {
            let input: Vec<u8> = if case % 3 == 1 {
                [first_flight(), rest].concat()
            } else {
                rest.to_vec()
            };
            let rep = runtime().block_on(respond_exchange(
                &rcfg,
                Inbox::all(&store),
                &outbound,
                LinkSignals::default(),
                &input[..],
                &mut out,
            ));
            // The caller's ephemeral secret is gone, so nothing after the
            // first flight can carry a valid tag.
            assert_eq!(rep.peer_auth, PeerAuthStatus::Unauthenticated);
            assert_custody_only_for_complete(&store, &rep.custody_given);
        }
        _ => {
            let rep = runtime()
                .block_on(call_exchange(
                    &ccfg,
                    &outbound,
                    Some(Inbox::all(&store)),
                    LinkSignals::default(),
                    rest,
                    &mut out,
                ))
                .expect("the item is in the session band");
            // Handshake message 2 depends on this run's fresh ephemeral,
            // which no input can know.
            assert_eq!(rep.peer_auth, PeerAuthStatus::Unauthenticated);
            assert_custody_only_for_complete(&store, &rep.custody_given);
        }
    }
});
