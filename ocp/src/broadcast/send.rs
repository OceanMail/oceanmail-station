// SPDX-License-Identifier: AGPL-3.0-only
//! Sending one OCP broadcast item on Mercury's broadcast port (station
//! #840, slice E4 of #823), **lab mode only**.
//!
//! A pass is one `CQFRAME <call> <bandwidth>` on the control port, which
//! names the sender (every Station decodes it, `ONE2MANY.md` §2), then the
//! item's FEC frames (ocp-draft §10.3) as KISS data frames on the broadcast
//! port. The order is §10.5's: the first pass sends the K original shards,
//! then repair shards; each later pass sends repair indices that no earlier
//! pass used. Repair indices stay below the repair window W(K, T, cap)
//! ([`fec::repair_window`]), so every listener with that cap can use them.
//! Once every index below W has gone out, the next pass starts again from
//! repair index 0: a listener ignores a shard it holds, and one that missed
//! it can use it (§10.5).
//!
//! Analogy: a lighthouse that first says its name, then flashes the
//! message; each later round flashes new spare pieces, so a ship that missed
//! some can fill the gaps.
//!
//! Nothing keys a radio outside lab mode before E10: [`LabOnly`] is the
//! only way to get a [`Sender`], and it exists only when
//! `OCEANMAIL_LAB_MODE` is exactly `1`. Tested against a fake Mercury and
//! in the S0 simulator only: no RF claim.

use super::kiss_encode;
use crate::fec::{self, Encoder, FecError};
use std::ffi::OsStr;
use std::fmt;
use std::io;
use tokio::io::{AsyncWrite, AsyncWriteExt};

/// The KISS command byte of a data frame on port 0. Mercury hands the
/// listener the same byte (`broadcast.rs` takes 0x00 to 0x02).
pub const KISS_DATA: u8 = 0x00;

/// The longest call sign a `CQFRAME` carries (Mercury `docs/TNC.md`,
/// "CQFRAME": "a CQ has room for 15 characters").
pub const MAX_CQ_CALL: usize = 15;

/// Why a send was refused.
#[derive(Debug)]
pub enum SendError {
    /// `OCEANMAIL_LAB_MODE` is not `1`: nothing is sent.
    NotLab,
    /// The item cannot be cut (empty, over the cap, bad T, ...).
    Fec(FecError),
    /// W is 0 for this item at this T: no repair a listener would use
    /// (§10.5: "a sender doesn't use a T so small that W is 0").
    NoRepairWindow {
        /// K, the original shard count.
        k: usize,
        /// The shard size.
        t: usize,
    },
    /// The call sign is empty, too long, or not printable ASCII without
    /// spaces.
    BadCall(String),
    /// Writing to Mercury failed.
    Io(io::Error),
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotLab => write!(
                f,
                "broadcast send is lab only: OCEANMAIL_LAB_MODE must be 1 (station #840)"
            ),
            Self::Fec(e) => write!(f, "{e}"),
            Self::NoRepairWindow { k, t } => write!(
                f,
                "repair window is 0 for K = {k} at T = {t}: use a larger shard size"
            ),
            Self::BadCall(c) => write!(
                f,
                "call sign {c:?} is not 1 to {MAX_CQ_CALL} printable characters without spaces"
            ),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for SendError {}

impl From<FecError> for SendError {
    fn from(e: FecError) -> Self {
        Self::Fec(e)
    }
}

impl From<io::Error> for SendError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Proof that this process runs in lab mode, as a value no code can make
/// without the environment ([`crate::keydir::LabMode`] is a plain flag for
/// lab keys). The only way to make one is
/// [`LabOnly::from_env`].
#[derive(Debug, Clone, Copy)]
pub struct LabOnly(());

impl LabOnly {
    /// Lab mode from the value of `OCEANMAIL_LAB_MODE`: exactly `1`, or
    /// refused.
    pub fn from_env(value: Option<&OsStr>) -> Result<Self, SendError> {
        match value {
            Some(v) if v == "1" => Ok(Self(())),
            _ => Err(SendError::NotLab),
        }
    }
}

/// One item's frames, pass by pass (§10.5).
pub struct Carousel {
    enc: Encoder,
    /// W: repair indices j < W.
    window: usize,
    /// Repair frames 0..W, cut once.
    repairs: Vec<Vec<u8>>,
    /// The next repair index to send.
    next: usize,
    /// Passes made so far.
    passes: usize,
}

impl Carousel {
    /// Cut `item` (its bytes exactly as the fingerprint covers them) at
    /// shard size `t` for a band with item cap `cap`
    /// ([`fec::BROADCAST_ITEM_MAX_BAND0`] on Band 0).
    pub fn new(item: &[u8], t: usize, cap: usize) -> Result<Self, SendError> {
        let enc = Encoder::new(item, t, cap)?;
        let window = fec::repair_window(enc.k(), t, cap);
        if window == 0 {
            return Err(SendError::NoRepairWindow { k: enc.k(), t });
        }
        let repairs = enc.repair_frames(0, window)?;
        Ok(Self {
            enc,
            window,
            repairs,
            next: 0,
            passes: 0,
        })
    }

    /// K, the number of original shards.
    pub fn k(&self) -> usize {
        self.enc.k()
    }

    /// W, the repair window: every repair index sent is below it.
    pub fn window(&self) -> usize {
        self.window
    }

    /// Passes made so far.
    pub fn passes(&self) -> usize {
        self.passes
    }

    /// The frames of the next pass: in the first pass the K originals in
    /// index order, then `repairs` repair frames, in index order from the
    /// first repair index not sent yet. Past W the indices start again at
    /// repair index 0.
    pub fn next_pass(&mut self, repairs: usize) -> Vec<Vec<u8>> {
        let mut out = if self.passes == 0 {
            self.enc.original_frames()
        } else {
            Vec::new()
        };
        for _ in 0..repairs {
            out.push(self.repairs[self.next].clone());
            self.next = (self.next + 1) % self.window;
        }
        self.passes += 1;
        out
    }
}

/// Check a call sign for `CQFRAME`: 1 to [`MAX_CQ_CALL`] printable ASCII
/// characters, no space, so the control line can't carry a second command.
pub fn check_call(call: &str) -> Result<(), SendError> {
    let ok =
        !call.is_empty() && call.len() <= MAX_CQ_CALL && call.bytes().all(|b| b.is_ascii_graphic());
    if ok {
        Ok(())
    } else {
        Err(SendError::BadCall(call.to_string()))
    }
}

/// Sends passes to one Mercury: its control and broadcast connections.
pub struct Sender<C, B> {
    ctl: C,
    bc: B,
    call: String,
    bandwidth: u32,
}

impl<C: AsyncWrite + Unpin, B: AsyncWrite + Unpin> Sender<C, B> {
    /// A sender that names itself `call` in each pass's `CQFRAME`, with
    /// `bandwidth` (Hz) as its argument. Refused outside lab mode, which
    /// `_lab` proves.
    pub fn new(
        _lab: LabOnly,
        ctl: C,
        bc: B,
        call: &str,
        bandwidth: u32,
    ) -> Result<Self, SendError> {
        check_call(call)?;
        Ok(Self {
            ctl,
            bc,
            call: call.to_string(),
            bandwidth,
        })
    }

    /// One pass: `CQFRAME` on the control port, then `frames` as KISS data
    /// frames on the broadcast port, in order. Returns once Mercury has
    /// taken the bytes, not once they are on the air.
    pub async fn send_pass(&mut self, frames: &[Vec<u8>]) -> Result<(), SendError> {
        let cq = format!("CQFRAME {} {}\r", self.call, self.bandwidth);
        self.ctl.write_all(cq.as_bytes()).await?;
        self.ctl.flush().await?;
        for f in frames {
            self.bc.write_all(&kiss_encode(KISS_DATA, f)).await?;
        }
        self.bc.flush().await?;
        Ok(())
    }

    /// The two connections back.
    pub fn into_inner(self) -> (C, B) {
        (self.ctl, self.bc)
    }
}

#[cfg(test)]
mod tests;
