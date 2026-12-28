// SPDX-License-Identifier: AGPL-3.0-only
//! Opening a sealed OMail object (station #657). Every Band 2 object a
//! Station receives goes through `seal::open`, so a hostile one must not
//! crash it.
//!
//! Input: the object bytes, opened with fixed lab keys. Checks:
//! - no panic, and a huge declared length or count is refused before
//!   anything is reserved from it;
//! - nothing opens unless it carries a valid signature by the fixed
//!   signer, which only the seeds have: an `Ok` must come from a seed's
//!   signed bytes, so its object is Band 2 and its signer is that key.
#![no_main]

use libfuzzer_sys::fuzz_target;
use oceanmail_ocp::omail::Class;
use oceanmail_ocp::seal::{open, OpenKey, SignKey};
use oceanmail_ocp_fuzz::{omail_open_secret, omail_sign_secret};
use std::sync::OnceLock;

fn keys() -> &'static (OpenKey, SignKey) {
    static K: OnceLock<(OpenKey, SignKey)> = OnceLock::new();
    K.get_or_init(|| {
        (
            OpenKey::from_secret_bytes(omail_open_secret()),
            SignKey::from_secret_bytes(omail_sign_secret()),
        )
    })
}

fuzz_target!(|data: &[u8]| {
    let (me, signer) = keys();
    let v = signer.verifier();
    if let Ok(o) = open(data, me, |id| (*id == v.id).then(|| v.clone())) {
        assert_eq!(o.signer, v.id);
        assert_eq!(o.object.outer.class, Class::Ordinary);
    }
});
