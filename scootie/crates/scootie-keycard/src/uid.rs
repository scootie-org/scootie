//! UID normalization — the single entry point for every card id, ported from
//! `keycard-service/keycard/uid.go`. A UID stored in any other shape can never
//! match a tap, so both sides of a comparison go through here.

/// The sentinel meaning "this vehicle wants no physical master". Unlike an empty
/// master list it does not re-arm first-boot bootstrap.
pub const MASTER_DISABLED: &str = "NONE";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UidError {
    Empty,
    Invalid,
}

/// Uppercase hex, separators stripped. Accepts `NONE`. 1–10 bytes (2–20 hex
/// digits, even length), the widest an NCI notification can carry.
pub fn normalize_uid(input: &str) -> Result<String, UidError> {
    let stripped: String = input
        .chars()
        .filter(|c| !matches!(c, ':' | '-' | ' ' | '.'))
        .collect();
    let uid = stripped.trim().to_uppercase();

    if uid.is_empty() {
        return Err(UidError::Empty);
    }
    if uid == MASTER_DISABLED {
        return Ok(uid);
    }
    if uid.len() < 2 || uid.len() > 20 || !uid.len().is_multiple_of(2) {
        return Err(UidError::Invalid);
    }
    if !uid.bytes().all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b)) {
        return Err(UidError::Invalid);
    }
    Ok(uid)
}

/// ISO/IEC 14443-3 reserves a first UID byte of `0x08` on a 4-byte UID for
/// random IDs. A physical keycard never presents one, whereas a phone that
/// does not answer as a phone key usually presents a different `08xxxxxx`
/// random UID on every tap.
pub fn is_random_uid(uid: &str) -> bool {
    uid.len() == 8 && uid.as_bytes()[..2].eq_ignore_ascii_case(b"08")
}

/// A card UID as read from the reader, in the one canonical shape: uppercase
/// hex, no separators.
pub fn uid_from_bytes(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02X}"));
    }
    s
}

#[cfg(test)]
#[path = "../tests/unit/uid.rs"]
mod tests;
