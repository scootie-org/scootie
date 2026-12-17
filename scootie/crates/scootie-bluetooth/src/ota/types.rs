//! OTA data types and wire vocabulary.
//!
//! The raw `0xB0..0xB2` frame codec is gone: the receiver is driven through
//! typed [`crate::ota::receiver::Control`] values, and the phone speaks CBOR.
//! What remains here is the data model plus the opcodes and limits the
//! receiver's status payloads still use.

// Scooter → phone status opcodes.
pub const OP_START_ACK: u8 = 0x81;
pub const OP_ACK: u8 = 0x82;
pub const OP_COMPLETE_ACK: u8 = 0x83;
pub const OP_INSTALL_PROGRESS: u8 = 0x84;
pub const OP_ABORT_ACK: u8 = 0x85;
pub const OP_ERROR: u8 = 0x86;

// START_ACK status codes.
pub const START_RESUME: u8 = 0x00;
pub const START_NEW: u8 = 0x01;
pub const START_NO_SPACE: u8 = 0x10;
pub const START_BUSY: u8 = 0x11;
pub const START_BAD_PARAMS: u8 = 0x12;
pub const START_INSTALLING: u8 = 0x13;
pub const START_ALREADY_INSTALLED: u8 = 0x14;

// ACK flag bits: a gap was detected, resend from `acked_offset`.
pub const ACK_FLAG_REWIND: u8 = 0x01;

// COMPLETE_ACK status codes.
pub const COMPLETE_OK: u8 = 0x00;
pub const COMPLETE_SHA_MISMATCH: u8 = 0x01;
pub const COMPLETE_SIZE_MISMATCH: u8 = 0x02;
pub const COMPLETE_QUEUE_FAILED: u8 = 0x03;

// INSTALL_PROGRESS phases.
pub const PHASE_VERIFYING: u8 = 0x00;
pub const PHASE_INSTALLING: u8 = 0x01;
pub const PHASE_PENDING_REBOOT: u8 = 0x02;
pub const PHASE_SUCCESS: u8 = 0x04;
pub const PHASE_FAILURE: u8 = 0x05;
pub const PHASE_IDLE: u8 = 0x06;

// ERROR codes.
pub const ERR_INTERNAL: u8 = 0x03;
pub const ERR_WRITE_FAILED: u8 = 0x04;
pub const ERR_NO_SESSION: u8 = 0x06;

// Range (zchunk delta) status opcodes and codes.
pub const OP_RANGE_OPEN_ACK: u8 = 0x87;
pub const OP_RANGE_END_ACK: u8 = 0x89;

pub const RANGE_OK: u8 = 0x00;
pub const RANGE_NO_SPACE: u8 = 0x10;
pub const RANGE_BUSY: u8 = 0x11;
pub const RANGE_BAD_PARAMS: u8 = 0x12;
pub const RANGE_INSTALLING: u8 = 0x13;
pub const RANGE_ALREADY_INSTALLED: u8 = 0x14;

/// The largest data chunk accepted: a full ATT-MTU-247 write minus the 3-byte
/// ATT header and the 4-byte offset prefix.
pub const MAX_CHUNK_SIZE: u16 = 240;
/// One range request covers 1 B .. 1 MiB.
pub const MAX_RANGE_LEN: u32 = 1_048_576;
/// Ranges the phone may keep in flight, announced in RANGE_OPEN_ACK.
pub const MAX_RANGES_IN_FLIGHT: u8 = 4;
/// A release tag is at most 32 UTF-8 bytes.
pub const MAX_TAG_LEN: usize = 32;

/// A bundle target component.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Component {
    Mdb,
    Dbc,
    /// The nRF52 firmware zip: staged here, then flashed over the serial link.
    Nrf,
    /// A `.scootiemap` synchronized over a phone range session; never a bundle.
    Map,
}

impl Component {
    /// The name used in staging paths and install-progress field names.
    pub fn name(self) -> &'static str {
        match self {
            Component::Mdb => "mdb",
            Component::Dbc => "dbc",
            Component::Nrf => "nrf",
            Component::Map => "map",
        }
    }
}

/// One OTA transfer request (`ota.start`'s CBOR fields, typed).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Start {
    pub version: u8,
    pub component: Component,
    pub chunk_size: u16,
    pub total_size: u32,
    pub sha256: [u8; 32],
    pub bundle_id: String,
}

/// A phone range session: the board/tag whose image it serves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RangeOpen {
    pub component: Component,
    pub tag: String,
    pub image_size: u64,
    pub zck_sha256: [u8; 32],
}

/// One requested range. Requests are never coalesced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RangeReq {
    pub offset: u64,
    pub len: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RangeOpenAck {
    pub status: u8,
    pub max_in_flight: u8,
}

/// `reused` are bytes the board already had, `fetched` bytes it pulled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RangeEndAck {
    pub fetched: u64,
    pub reused: u64,
}

/// A bundle id is joined into staging paths verbatim, so it is restricted to a
/// filename-safe charset: first char alphanumeric, rest `[A-Za-z0-9._-]`.
pub fn valid_bundle_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    bytes.iter().enumerate().all(|(i, &c)| match c {
        b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' => true,
        b'.' | b'_' | b'-' => i > 0,
        _ => false,
    })
}
