//! Which names a Station may have (ADR-011 section 2).
//!
//! The Server refuses any other name when the Station registers
//! (oceanmail-server `accounts/names.rs`, `AccountName::vessel`), so the
//! Station refuses it first: here before a registration is sent, and in
//! `oceanmail-station-setup` and the installer before the name is stored.
//! The three are held to one list, `tests/vectors/station_names.json`.

/// What a refused name is told. The setup tool says the same.
pub const RULE: &str = "a Station name is the vessel's call sign (such as WDC1234 or WKRP), or \
    for a vessel without one the boat name, a hyphen and 4 characters without 0, o, 1, l or i \
    (such as seawitch-7k2q)";

/// Names of four letters that the Server keeps for itself.
const RESERVED: [&str; 2] = ["root", "ship"];

/// `raw` trimmed and in lower case, when the Server takes it as a Station
/// name; otherwise `None`.
pub fn station_name(raw: &str) -> Option<String> {
    let name = raw.trim().to_ascii_lowercase();
    let ok = name.len() <= 32
        && !RESERVED.contains(&name.as_str())
        && (is_call_sign(&name) || is_ship_call(&name) || is_interim_name(&name));
    ok.then_some(name)
}

/// 3 to 7 letters and digits: a prefix of 1 to 3 with a letter in it, a
/// digit, and at least one more (`wdc1234`, `kd7abc`, `9v1xx`).
fn is_call_sign(name: &str) -> bool {
    let b = name.as_bytes();
    (3..=7).contains(&b.len())
        && b.iter().all(u8::is_ascii_alphanumeric)
        && (1..=3).any(|i| {
            i + 1 < b.len() && b[i].is_ascii_digit() && b[..i].iter().any(u8::is_ascii_alphabetic)
        })
}

/// Four letters, as many ships have (`wkrp`).
fn is_ship_call(name: &str) -> bool {
    name.len() == 4 && name.bytes().all(|c| c.is_ascii_lowercase())
}

/// Boat name, hyphen, 4 characters that are easy to spell over voice radio.
fn is_interim_name(name: &str) -> bool {
    name.split_once('-').is_some_and(|(boat, suffix)| {
        !boat.is_empty()
            && boat.bytes().all(|c| c.is_ascii_alphanumeric())
            && suffix.len() == 4
            && suffix
                .bytes()
                .all(|c| b"abcdefghjkmnpqrstuvwxyz23456789".contains(&c))
    })
}
