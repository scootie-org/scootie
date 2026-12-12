//! Phone credential store and the v1 phone unlock proof.
//!
//! A phone credential is a 91-byte DER SubjectPublicKeyInfo for a P-256 key;
//! its id is the uppercase hex of the first 16 bytes of SHA-256 over that DER.
//!
//! Public keys live in the broker setting `keycard.phone-keys`, encoded as one
//! uppercase hex DER per line. Loading is all-or-nothing: one bad line makes
//! the whole store unhealthy and empty rather than partially usable. An
//! unhealthy store still lets physical cards work; only phone reads and
//! mutations fail.

use std::collections::BTreeMap;
use std::fmt;

use p256::ecdsa::signature::hazmat::PrehashVerifier;
use p256::ecdsa::{Signature, VerifyingKey};
use p256::pkcs8::DecodePublicKey;
use p256::PublicKey;
use rand::RngCore;
use sha2::{Digest, Sha256};

/// The phone application's v1 proof: both sides sign this domain prefix plus
/// the per-tap challenge, so a signature cannot be replayed as anything else.
pub const PHONE_DOMAIN: &[u8] = b"scootie-phone-unlock-v1\0";

/// A P-256 SPKI is exactly this long; anything else is not a credential.
pub const PHONE_SPKI_LEN: usize = 91;

/// Broker setting containing enrolled P-256 public keys (never private keys).
pub const KEY_PHONES: &str = "keycard.phone-keys";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PhoneError {
    /// The DER blob is not exactly [`PHONE_SPKI_LEN`] bytes.
    InvalidKeyLength,
    /// The blob is not a DER SPKI for a P-256 public key.
    InvalidKey,
    /// The APDU response framing (length, version byte, `90 00`) is wrong.
    InvalidResponse,
    /// The embedded signature is not a valid DER ECDSA signature over the
    /// expected digest.
    InvalidSignature,
    /// The store itself is damaged; phone auth and mutations are disabled.
    Fault(String),
    /// No entropy source was available for a challenge.
    Entropy,
}

impl fmt::Display for PhoneError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PhoneError::InvalidKeyLength => write!(f, "invalid phone key length"),
            PhoneError::InvalidKey => write!(f, "phone key must be P-256"),
            PhoneError::InvalidResponse => write!(f, "invalid phone response"),
            PhoneError::InvalidSignature => write!(f, "invalid phone signature"),
            PhoneError::Fault(reason) => write!(f, "{reason}"),
            PhoneError::Entropy => write!(f, "no entropy source for phone challenge"),
        }
    }
}

impl std::error::Error for PhoneError {}

/// Uppercase hex of the first 16 bytes of SHA-256(der): the credential id.
pub fn phone_fingerprint(der: &[u8]) -> String {
    let digest = Sha256::digest(der);
    hex_upper(&digest[..16])
}

/// Accept exactly a 91-byte DER SPKI that parses as a P-256 public key.
pub fn validate_phone_key(der: &[u8]) -> Result<(), PhoneError> {
    if der.len() != PHONE_SPKI_LEN {
        return Err(PhoneError::InvalidKeyLength);
    }
    PublicKey::from_public_key_der(der).map_err(|_| PhoneError::InvalidKey)?;
    Ok(())
}

fn hex_upper(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use fmt::Write as _;
        let _ = write!(s, "{byte:02X}");
    }
    s
}

fn decode_hex(line: &str) -> Option<Vec<u8>> {
    if !line.is_ascii() || !line.len().is_multiple_of(2) {
        return None;
    }
    (0..line.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&line[i..i + 2], 16).ok())
        .collect()
}

/// Fingerprint-ordered credential cache; the broker owns persistence.
#[derive(Clone, Debug)]
pub struct PhoneStore {
    keys: BTreeMap<String, Vec<u8>>,
    fault: Option<String>,
}

impl Default for PhoneStore {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl PhoneStore {
    /// A healthy store that never touches disk (tests, harness injection).
    pub fn in_memory() -> PhoneStore {
        PhoneStore {
            keys: BTreeMap::new(),
            fault: None,
        }
    }

    /// Decode the broker value. Invalid input disables the whole phone store.
    pub fn from_raw(text: &str) -> PhoneStore {
        let mut store = Self::in_memory();
        for (index, line) in text.split('\n').enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let der = match decode_hex(line) {
                Some(der) if validate_phone_key(&der).is_ok() => der,
                _ => {
                    store.keys.clear();
                    store.fault = Some(format!("invalid phone credential at line {}", index + 1));
                    return store;
                }
            };
            store.keys.insert(phone_fingerprint(&der), der);
        }
        store
    }

    /// `Ok(())` while phone auth is usable, the stored fault otherwise.
    pub fn health(&self) -> Result<(), PhoneError> {
        match &self.fault {
            Some(reason) => Err(PhoneError::Fault(reason.clone())),
            None => Ok(()),
        }
    }

    /// Whether this exact DER is enrolled (a fingerprint collision with a
    /// different key does not count).
    pub fn has(&self, der: &[u8]) -> bool {
        self.keys
            .get(&phone_fingerprint(der))
            .is_some_and(|stored| stored.as_slice() == der)
    }

    /// Enrolled fingerprints, sorted (BTreeMap order).
    pub fn list(&self) -> Vec<String> {
        self.keys.keys().cloned().collect()
    }

    /// Canonical broker value; keys are sorted by fingerprint.
    pub fn raw(&self) -> String {
        let mut content = String::with_capacity(self.keys.len() * (PHONE_SPKI_LEN * 2 + 1));
        for der in self.keys.values() {
            content.push_str(&hex_upper(der));
            content.push('\n');
        }
        content
    }

    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            keys: BTreeMap::new(),
            fault: Some(reason.into()),
        }
    }

    /// Enrol in a staged cache. The service commits it only after a broker ACK.
    pub fn add(&mut self, der: &[u8]) -> Result<(), PhoneError> {
        validate_phone_key(der)?;
        self.ensure_healthy()?;
        let id = phone_fingerprint(der);
        if self.keys.contains_key(&id) {
            return Ok(());
        }
        self.keys.insert(id.clone(), der.to_vec());
        Ok(())
    }

    /// Remove a fingerprint (case-insensitive). `false` means it was absent.
    pub fn remove(&mut self, id: &str) -> Result<bool, PhoneError> {
        self.ensure_healthy()?;
        let id = id.trim().to_uppercase();
        let Some(_) = self.keys.remove(&id) else {
            return Ok(false);
        };
        Ok(true)
    }

    /// Drop every credential in the staged cache.
    pub fn clear(&mut self) -> Result<(), PhoneError> {
        self.ensure_healthy()?;
        self.keys.clear();
        Ok(())
    }

    fn ensure_healthy(&self) -> Result<(), PhoneError> {
        self.health()
    }
}

/// SHA-256(`PHONE_DOMAIN` || challenge): the digest the phone signs and the
/// scooter verifies.
pub fn phone_digest(challenge: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(PHONE_DOMAIN);
    hasher.update(challenge);
    hasher.finalize().into()
}

/// 32 fresh bytes from the OS entropy source for one unlock exchange.
pub fn random_challenge() -> Result<[u8; 32], PhoneError> {
    let mut challenge = [0u8; 32];
    rand::rngs::OsRng
        .try_fill_bytes(&mut challenge)
        .map_err(|_| PhoneError::Entropy)?;
    Ok(challenge)
}

/// Verify a phone's `01 <91-byte SPKI> <DER ECDSA signature> 90 00` response
/// over the per-tap challenge, returning the authenticated key.
pub fn verify_phone_response(
    resp: &[u8],
    challenge: &[u8],
) -> Result<[u8; PHONE_SPKI_LEN], PhoneError> {
    if challenge.len() != 32 {
        return Err(PhoneError::InvalidResponse);
    }
    // Wire framing: version byte, one SPKI, a DER signature (at least 8 and
    // at most 80 bytes), then the success status word.
    if resp.len() < 1 + PHONE_SPKI_LEN + 8 + 2
        || resp.len() > 1 + PHONE_SPKI_LEN + 80 + 2
        || resp[0] != 0x01
        || resp[resp.len() - 2] != 0x90
        || resp[resp.len() - 1] != 0x00
    {
        return Err(PhoneError::InvalidResponse);
    }

    let der = &resp[1..1 + PHONE_SPKI_LEN];
    validate_phone_key(der)?;
    let public = PublicKey::from_public_key_der(der).map_err(|_| PhoneError::InvalidKey)?;
    let signature = Signature::from_der(&resp[1 + PHONE_SPKI_LEN..resp.len() - 2])
        .map_err(|_| PhoneError::InvalidSignature)?;
    VerifyingKey::from(public)
        .verify_prehash(&phone_digest(challenge), &signature)
        .map_err(|_| PhoneError::InvalidSignature)?;

    let mut authenticated = [0u8; PHONE_SPKI_LEN];
    authenticated.copy_from_slice(der);
    Ok(authenticated)
}

// PHONE_SPKI_LEN is a compile-time guarantee for the fixed-size return.
const _: () = assert!(PHONE_SPKI_LEN == 91);

#[cfg(test)]
#[path = "../tests/unit/phone.rs"]
mod tests;
