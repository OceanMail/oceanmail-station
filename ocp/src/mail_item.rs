// SPDX-License-Identifier: AGPL-3.0-only
//! OCP mail items: the `OCEANMAIL-MAIL 1` and `OCEANMAIL-MAIL 2` (xz) item
//! format the Station mail path carries (ocp-draft §1 rule 3; station #111,
//! ADR-014). Moved here from `src/bin/oceanmail-ocp.rs` (station #334) so
//! the fuzz crate can reach the parser; the behaviour is unchanged.
//!
//! An item is `OCEANMAIL-MAIL 1\n`, `from <sender>\n`, one `rcpt <addr>\n`
//! per recipient, an empty line, then the RFC 5322 message. Version 2 has
//! the same header and the message as one xz stream.

use std::borrow::Cow;

/// Version line of an uncompressed (version 1) item.
pub const MAIL_MAGIC: &str = "OCEANMAIL-MAIL 1";
/// Station #111 (ADR-014, project #38 stage C): same header as version 1,
/// the message as one xz stream (`xz_compress`).
pub const MAIL_MAGIC_XZ: &str = "OCEANMAIL-MAIL 2";
/// Largest message a version 2 item may decompress to. The Station has no
/// configured mail size limit (`--max-item-bytes` caps item bytes on the
/// link, not the message), so this is the fixed bound (Primary's ruling on
/// station #111). A larger output is refused and the item is set aside.
pub const MAX_MAIL_BYTES: usize = 32 * 1024 * 1024;
/// Decoder memory limit. Preset 9 needs about 65 MiB (64 MiB dictionary);
/// a stream that asks for more is refused rather than decoded.
pub const XZ_DECODER_MEMLIMIT: u64 = 96 * 1024 * 1024;

/// Conservative envelope-address shape:
/// no option, whitespace or shell syntax.
pub fn addr_ok(a: &str) -> bool {
    if a.is_empty() || a.starts_with('-') || a.len() > 320 {
        return false;
    }
    let (local, domain) = match a.split_once('@') {
        Some((l, d)) => (l, Some(d)),
        None => (a, None),
    };
    !local.is_empty()
        && local
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._%+=!#&*/?^`{|}~-".contains(c))
        && domain.is_none_or(|d| {
            !d.is_empty()
                && d.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        })
}

/// Build a version 1 (uncompressed) OCP mail item. `sender` "" or "<>" is
/// the null sender.
pub fn mail_item(sender: &str, rcpts: &[String], message: &[u8]) -> Vec<u8> {
    mail_item_with(MAIL_MAGIC, sender, rcpts, message)
}

/// Build a mail item with version line `magic` ([`MAIL_MAGIC`], or
/// [`MAIL_MAGIC_XZ`] when `body` is already one xz stream). `body` is copied
/// as given. Nothing is checked here: the caller checks the envelope with
/// [`addr_ok`] first, since an address with a newline would break the
/// header. `sender` "" or "<>" is the null sender.
pub fn mail_item_with(magic: &str, sender: &str, rcpts: &[String], body: &[u8]) -> Vec<u8> {
    let sender = if sender.is_empty() { "<>" } else { sender };
    let mut out = format!("{magic}\nfrom {sender}\n");
    for r in rcpts {
        out.push_str(&format!("rcpt {r}\n"));
    }
    out.push('\n');
    let mut v = out.into_bytes();
    v.extend_from_slice(body);
    v
}

/// The message as one xz stream: LZMA2 preset 9|extreme, CRC64 check, as
/// `uuxcomp_like` in `lab/s0-sim/corpus.py` but with every header kept
/// (DKIM must survive). Deterministic: liblzma is bundled at a pinned
/// version and runs single-threaded, so the same input gives the same bytes.
///
/// The dictionary is capped at the message size ([`xz_dict_size`], station
/// #647): a dictionary larger than the input finds no more matches, so the
/// LZMA2 data is the same as preset 9's 64 MiB dictionary would give, while
/// the encoder reserves a few MiB for a small message instead of about
/// 674 MiB. Only the dictionary-size byte in the block header (and the
/// header's CRC32) records the cap.
pub fn xz_compress(message: &[u8]) -> Result<Vec<u8>, String> {
    use liblzma::stream::{Action, Check, Filters, LzmaOptions, Status, Stream, PRESET_EXTREME};
    let mut opts = LzmaOptions::new_preset(9 | PRESET_EXTREME).map_err(|e| e.to_string())?;
    opts.dict_size(xz_dict_size(message.len()));
    let mut filters = Filters::new();
    filters.lzma2(&opts);
    let mut s = Stream::new_stream_encoder(&filters, Check::Crc64).map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(message.len() / 2 + 64);
    loop {
        let consumed = s.total_in() as usize;
        if out.len() == out.capacity() {
            out.reserve(out.capacity().max(4096));
        }
        match s
            .process_vec(&message[consumed..], &mut out, Action::Finish)
            .map_err(|e| e.to_string())?
        {
            Status::StreamEnd => return Ok(out),
            Status::MemNeeded => return Err("encoder made no progress".into()),
            Status::Ok | Status::GetCheck => {}
        }
    }
}

/// LZMA2 dictionary size for a message of `len` bytes: the message size,
/// at least liblzma's 4 KiB minimum and at most preset 9's 64 MiB (OCP lead's
/// ruling on station #647, from Baltar's measurements on #226).
pub fn xz_dict_size(len: usize) -> u32 {
    const MIN: usize = 4 << 10;
    const MAX: usize = 64 << 20;
    len.clamp(MIN, MAX) as u32
}

/// Why a version 2 body did not decompress.
#[derive(Debug, PartialEq)]
pub enum XzError {
    /// The output passed this many bytes (the cap): refused, possibly a
    /// decompression bomb.
    TooLarge(usize),
    /// Not one valid xz stream (corrupt, truncated, failed check, trailing
    /// bytes, or over the decoder memory limit).
    Bad(String),
    /// liblzma could not allocate memory (`Error::Mem`). Says nothing about
    /// the stream, so the item is kept and tried again (station #226 N2).
    NoMemory,
}

/// A liblzma decoder error as an `XzError`. Only an allocation failure is
/// retryable; everything else, `Error::MemLimit` included, is about the
/// stream.
pub fn xz_error(e: liblzma::stream::Error) -> XzError {
    match e {
        liblzma::stream::Error::Mem => XzError::NoMemory,
        e => XzError::Bad(e.to_string()),
    }
}

impl std::fmt::Display for XzError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            XzError::TooLarge(cap) => write!(f, "message over {cap} bytes decompressed"),
            XzError::Bad(e) => write!(f, "bad xz body ({e})"),
            XzError::NoMemory => write!(f, "out of memory decompressing the xz body"),
        }
    }
}

/// Decompress one xz stream into at most `cap` bytes. The check the stream
/// declares (CRC32, CRC64 or SHA-256) is verified; with flags 0 a stream
/// that declares no check (`Check::None`) decodes unverified, guarded only
/// by its xz and LZMA2 structure (`enqueue` always writes CRC64; station
/// #226 N6). Anything after the stream is an error. The output never
/// grows past `cap + 1` bytes, whatever the stream claims.
pub fn xz_decompress(body: &[u8], cap: usize) -> Result<Vec<u8>, XzError> {
    use liblzma::stream::{Action, Status, Stream};
    let mut s = Stream::new_stream_decoder(XZ_DECODER_MEMLIMIT, 0).map_err(xz_error)?;
    let mut out: Vec<u8> = Vec::new();
    loop {
        let consumed = s.total_in() as usize;
        if out.len() > cap {
            return Err(XzError::TooLarge(cap));
        }
        if out.len() == out.capacity() {
            // Grow in steps, never past one byte over the cap.
            let room = (cap + 1 - out.len()).min(out.capacity().max(64 * 1024));
            out.reserve_exact(room);
        }
        let status = s
            .process_vec(&body[consumed..], &mut out, Action::Finish)
            .map_err(xz_error)?;
        if out.len() > cap {
            return Err(XzError::TooLarge(cap));
        }
        match status {
            Status::StreamEnd => {
                return if s.total_in() as usize == body.len() {
                    Ok(out)
                } else {
                    Err(XzError::Bad("bytes after the xz stream".into()))
                };
            }
            // No progress with room left for output: the input ended
            // before the stream did.
            Status::MemNeeded => return Err(XzError::Bad("truncated xz stream".into())),
            Status::Ok | Status::GetCheck => {}
        }
    }
}

/// A parsed mail item: sender, recipients and the message (decompressed for
/// version 2, borrowed from the item for version 1).
pub type MailItem<'a> = (String, Vec<String>, Cow<'a, [u8]>);

/// Why `parse_mail_item` failed.
#[derive(Debug, PartialEq)]
pub enum MailItemError {
    /// The item itself is bad: it is set aside.
    Bad(String),
    /// The Station could not decide now (out of memory): the item is kept,
    /// unmarked, and tried again on a later pass (station #226 N2).
    Retry(String),
}

impl std::fmt::Display for MailItemError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MailItemError::Bad(e) | MailItemError::Retry(e) => f.write_str(e),
        }
    }
}

impl From<&str> for MailItemError {
    fn from(e: &str) -> Self {
        MailItemError::Bad(e.into())
    }
}

impl From<String> for MailItemError {
    fn from(e: String) -> Self {
        MailItemError::Bad(e)
    }
}

impl From<XzError> for MailItemError {
    fn from(e: XzError) -> Self {
        match e {
            XzError::NoMemory => MailItemError::Retry(e.to_string()),
            e => MailItemError::Bad(e.to_string()),
        }
    }
}

/// Newest `OCEANMAIL-MAIL` version this Station reads.
pub const MAIL_VERSION_NEWEST: u8 = 2;

/// Parse an OCP mail item (version 1 or 2) into (sender, recipients,
/// message). A version 2 message is decompressed, bounded by
/// `MAX_MAIL_BYTES`.
pub fn parse_mail_item(item: &[u8]) -> Result<MailItem<'_>, MailItemError> {
    parse_mail_item_upto(item, MAIL_VERSION_NEWEST)
}

/// `parse_mail_item` for a reader that knows versions up to `newest` only.
/// Station #233 (CMP-5): `newest` 1 is a reader from before station #111,
/// which refuses every item that is not version 1 with the error those
/// builds give. The version line must match exactly: any other version,
/// spelling or spacing is refused before the rest of the item is read.
pub fn parse_mail_item_upto(item: &[u8], newest: u8) -> Result<MailItem<'_>, MailItemError> {
    let (sender, rcpts, compressed, body) = envelope(item, newest)?;
    let msg = if compressed {
        Cow::Owned(xz_decompress(body, MAX_MAIL_BYTES)?)
    } else {
        Cow::Borrowed(body)
    };
    Ok((sender, rcpts, msg))
}

/// The envelope of a mail item (version 1 or 2): sender and recipients,
/// checked as `parse_mail_item` checks them. The message is not read, so a
/// version 2 body is never decompressed, and `item` may stop anywhere after
/// the envelope's empty line (station #645: the Band 2 scope of every
/// queued item, read before each call's OFFER).
pub fn mail_envelope(item: &[u8]) -> Result<(String, Vec<String>), MailItemError> {
    let (sender, rcpts, _, _) = envelope(item, MAIL_VERSION_NEWEST)?;
    Ok((sender, rcpts))
}

/// Longest message header `message_head` decompresses from a version 2 item
/// (station #665): far more than any real header block, and a bounded cost
/// for a record that needs only the Message-ID.
pub const MAX_HEAD_BYTES: usize = 64 * 1024;

/// The message header block of a mail item: the message up to and including
/// its first empty line (a line that is empty once a trailing CR is
/// dropped), or the whole message when it has none. The envelope is checked
/// as `parse_mail_item` checks it. A version 2 message is decompressed only
/// that far, and an error past `cap` bytes; a version 1 message is borrowed.
/// Bytes after the header are never decoded, so a version 2 stream that is
/// broken after the header, or whose check fails, is not detected here:
/// `parse_mail_item` reads the whole item (station #226 N3).
pub fn message_head(item: &[u8], cap: usize) -> Result<Cow<'_, [u8]>, MailItemError> {
    let (_, _, compressed, body) = envelope(item, MAIL_VERSION_NEWEST)?;
    Ok(if compressed {
        Cow::Owned(xz_decompress_head(body, cap)?)
    } else {
        Cow::Borrowed(&body[..header_end(body).unwrap_or(body.len())])
    })
}

/// Longest Message-ID recorded in spool evidence (RFC 5322 line limit).
pub const MAX_MESSAGE_ID_BYTES: usize = 998;

/// The RFC 5322 Message-ID of `msg`, for correlating spool evidence with a
/// user's message. Only the header block is read (up to the first empty
/// line): the first `Message-ID` header, name matched case-insensitively,
/// folded lines unfolded, surrounding whitespace trimmed, the value otherwise
/// verbatim. `None` when absent, empty, over `MAX_MESSAGE_ID_BYTES` or not
/// UTF-8. A correlation key only: not authentication, authorization or
/// delivery evidence.
pub fn message_id(msg: &[u8]) -> Option<String> {
    let mut value: Option<Vec<u8>> = None;
    for line in msg.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            break;
        }
        if matches!(line[0], b' ' | b'\t') {
            // Continuation of the previous header; unfolding drops only the
            // line break.
            if let Some(v) = value.as_mut() {
                v.extend_from_slice(line);
            }
            continue;
        }
        if value.is_some() {
            break;
        }
        if let Some(colon) = line.iter().position(|&b| b == b':') {
            if line[..colon].eq_ignore_ascii_case(b"Message-ID") {
                value = Some(line[colon + 1..].to_vec());
            }
        }
    }
    let value = String::from_utf8(value?).ok()?;
    let value = value.trim();
    if value.is_empty() || value.len() > MAX_MESSAGE_ID_BYTES {
        return None;
    }
    Some(value.to_string())
}

/// End (exclusive) of the first empty line of `msg`, if a whole one is there.
fn header_end(msg: &[u8]) -> Option<usize> {
    let mut start = 0;
    for (i, &b) in msg.iter().enumerate() {
        if b == b'\n' {
            if matches!(&msg[start..i], b"" | b"\r") {
                return Some(i + 1);
            }
            start = i + 1;
        }
    }
    None
}

/// `xz_decompress` that stops at the end of the message header: the output
/// is decoded in steps of at most `HEAD_STEP` bytes and cut after its first
/// empty line. A stream that ends first gives the whole message. A header
/// (or a whole message) longer than `cap` bytes is `XzError::TooLarge`, so an
/// `Ok` result is never longer than `cap` (station #710). Unlike
/// `xz_decompress`, bytes after the header are not decoded and the stream's
/// check is not verified when the header ends first.
pub fn xz_decompress_head(body: &[u8], cap: usize) -> Result<Vec<u8>, XzError> {
    use liblzma::stream::{Action, Status, Stream};
    const HEAD_STEP: usize = 4 * 1024;
    let mut s = Stream::new_stream_decoder(XZ_DECODER_MEMLIMIT, 0).map_err(xz_error)?;
    let mut out: Vec<u8> = Vec::new();
    loop {
        if let Some(end) = header_end(&out) {
            // The empty line can end at byte cap + 1: the last step may fill
            // one byte past the cap.
            if end > cap {
                return Err(XzError::TooLarge(cap));
            }
            out.truncate(end);
            return Ok(out);
        }
        if out.len() > cap {
            return Err(XzError::TooLarge(cap));
        }
        if out.len() == out.capacity() {
            out.reserve_exact(HEAD_STEP.min(cap + 1 - out.len()));
        }
        let consumed = s.total_in() as usize;
        let status = s
            .process_vec(&body[consumed..], &mut out, Action::Finish)
            .map_err(xz_error)?;
        match status {
            Status::StreamEnd => {
                if let Some(end) = header_end(&out) {
                    if end > cap {
                        return Err(XzError::TooLarge(cap));
                    }
                    out.truncate(end);
                    return Ok(out);
                }
                if out.len() > cap {
                    return Err(XzError::TooLarge(cap));
                }
                return if s.total_in() as usize == body.len() {
                    Ok(out)
                } else {
                    Err(XzError::Bad("bytes after the xz stream".into()))
                };
            }
            Status::MemNeeded => return Err(XzError::Bad("truncated xz stream".into())),
            Status::Ok | Status::GetCheck => {}
        }
    }
}

/// The envelope of a mail item: sender, recipients, whether the message is
/// compressed (version 2), and the message bytes as stored.
#[allow(clippy::type_complexity)]
fn envelope(item: &[u8], newest: u8) -> Result<(String, Vec<String>, bool, &[u8]), MailItemError> {
    let end = item
        .windows(2)
        .position(|w| w == b"\n\n")
        .ok_or("no header end")?;
    let head = std::str::from_utf8(&item[..end]).map_err(|_| "header not UTF-8")?;
    let mut lines = head.split('\n');
    let compressed = match lines.next() {
        Some(MAIL_MAGIC) => false,
        Some(MAIL_MAGIC_XZ) if newest >= 2 => true,
        _ if newest < 2 => return Err("not an OCEANMAIL-MAIL 1 item".into()),
        _ => return Err("not an OCEANMAIL-MAIL 1 or 2 item".into()),
    };
    let mut sender = None;
    let mut rcpts = Vec::new();
    for l in lines {
        match l.split_once(' ') {
            Some(("from", a)) if sender.is_none() => sender = Some(a.to_string()),
            Some(("rcpt", a)) => rcpts.push(a.to_string()),
            _ => return Err(format!("bad header line {l:?}").into()),
        }
    }
    let sender = sender.ok_or("no sender")?;
    let sender = if sender == "<>" || addr_ok(&sender) {
        sender
    } else {
        return Err(format!("bad sender {sender:?}").into());
    };
    if rcpts.is_empty() {
        return Err("no recipients".into());
    }
    if let Some(r) = rcpts.iter().find(|r| !addr_ok(r)) {
        return Err(format!("bad recipient {r:?}").into());
    }
    Ok((sender, rcpts, compressed, &item[end + 2..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Station #645: the envelope alone, from a whole item or from its
    /// first bytes, and never the body.
    #[test]
    fn mail_envelope_reads_no_body() {
        let rcpts = vec!["b@b.test".to_string(), "c@c.test".to_string()];
        let v1 = mail_item("a@a.test", &rcpts, b"Subject: x\n\nbody\n");
        let want = ("a@a.test".to_string(), rcpts.clone());
        assert_eq!(mail_envelope(&v1), Ok(want.clone()));
        let end = v1.windows(2).position(|w| w == b"\n\n").unwrap() + 2;
        assert_eq!(mail_envelope(&v1[..end]), Ok(want.clone()));
        // A version 2 item whose body is not xz at all: the envelope still
        // reads, where parse_mail_item refuses the item.
        let v2 = mail_item_with(MAIL_MAGIC_XZ, "a@a.test", &rcpts, b"not xz");
        assert_eq!(mail_envelope(&v2), Ok(want));
        assert!(parse_mail_item(&v2).is_err());
        assert!(mail_envelope(&v1[..end - 1]).is_err(), "no envelope end");
        assert!(mail_envelope(b"OCEANMAIL-MAIL 3\nfrom a@a.test\nrcpt b@b.test\n\nx").is_err());
        let null = mail_item("", &rcpts, b"x");
        assert_eq!(mail_envelope(&null).unwrap().0, "<>");
    }

    /// The encoder before station #647: preset 9|extreme with its 64 MiB
    /// dictionary.
    fn uncapped(message: &[u8]) -> Vec<u8> {
        use liblzma::stream::{Action, Check, Status, Stream, PRESET_EXTREME};
        let mut s = Stream::new_easy_encoder(9 | PRESET_EXTREME, Check::Crc64).unwrap();
        let mut out = Vec::with_capacity(message.len() + 4096);
        loop {
            let consumed = s.total_in() as usize;
            if out.len() == out.capacity() {
                out.reserve(out.capacity());
            }
            match s
                .process_vec(&message[consumed..], &mut out, Action::Finish)
                .unwrap()
            {
                Status::StreamEnd => return out,
                Status::MemNeeded => panic!("no progress"),
                Status::Ok | Status::GetCheck => {}
            }
        }
    }

    /// Station #647 AC 1-2: the capped stream has the same length and the
    /// same LZMA2 data as the uncapped one; only the block header's
    /// dictionary-size byte (offset 16) and the header's CRC32 (20..24)
    /// differ, and it decodes with the decoder and its memory limit as is.
    #[test]
    fn capped_dictionary_changes_only_the_block_header() {
        let text: Vec<u8> =
            b"Subject: noon position\r\n\r\nLat 12N Lon 45W, wind NE 15 kn. ".repeat(3);
        let mut big = Vec::new();
        let mut x: u32 = 0x0647;
        while big.len() < 200 << 10 {
            // Text-like and only partly repetitive, so the matcher works.
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            big.extend_from_slice(&text[..(x >> 16) as usize % text.len()]);
            big.extend_from_slice(format!("{} ", x >> 8).as_bytes());
        }
        let cases: [&[u8]; 5] = [b"", b"x", &text, &big[..5000], &big];
        for m in cases {
            let (capped, old) = (xz_compress(m).unwrap(), uncapped(m));
            assert_eq!(capped.len(), old.len(), "{} bytes", m.len());
            let differ: Vec<usize> = (0..old.len()).filter(|&i| capped[i] != old[i]).collect();
            if m.is_empty() {
                // No block, so no dictionary size is recorded.
                assert!(differ.is_empty());
            } else {
                assert!(
                    differ.iter().all(|&i| i == 16 || (20..24).contains(&i)),
                    "{} bytes: {differ:?}",
                    m.len()
                );
                assert_ne!(
                    capped[16], old[16],
                    "the dictionary size byte records the cap"
                );
                assert_eq!(capped[24..], old[24..], "LZMA2 data and index unchanged");
            }
            assert_eq!(xz_decompress(&capped, MAX_MAIL_BYTES).unwrap(), m);
        }
    }

    #[test]
    fn dictionary_is_the_message_size_within_the_bounds() {
        assert_eq!(xz_dict_size(0), 4096);
        assert_eq!(xz_dict_size(1), 4096);
        assert_eq!(xz_dict_size(4096), 4096);
        assert_eq!(xz_dict_size(5000), 5000);
        assert_eq!(xz_dict_size(64 << 20), 64 << 20);
        assert_eq!(xz_dict_size(usize::MAX), 64 << 20);
    }
}
