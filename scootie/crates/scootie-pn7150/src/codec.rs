//! Pure NCI packet builders and framing parsers, with no I/O and no state.

use crate::Error;

// ---------------------------------------------------------------- constants

/// Bit position of the message type in the first header byte.
pub const MSG_TYPE_BIT: u8 = 5;
pub const MSG_TYPE_DATA: u8 = 0;
pub const MSG_TYPE_COMMAND: u8 = 1;
pub const MSG_TYPE_RESPONSE: u8 = 2;
pub const MSG_TYPE_NOTIFICATION: u8 = 3;

pub const GROUP_CORE: u8 = 0x00;
pub const GROUP_RF: u8 = 0x01;
pub const GROUP_STATUS: u8 = 0x08;

/// NCI core OIDs.
pub const CORE_RESET: u8 = 0x00;
pub const CORE_INIT: u8 = 0x01;
pub const CORE_SET_CONFIG: u8 = 0x02;
pub const CORE_GET_CONFIG: u8 = 0x03;
pub const CORE_CONN_CREDITS: u8 = 0x06;

/// NCI RF OIDs.
const RF_DISCOVER_MAP: u8 = 0x00;
pub const RF_DISCOVER: u8 = 0x03;
pub const RF_DISCOVER_SELECT: u8 = 0x04;
pub const RF_INTF_ACTIVATED: u8 = 0x05;
pub const RF_DEACTIVATE: u8 = 0x06;

/// NCI proprietary OIDs (PN7150).
pub const PROP_ACT: u8 = 0x02;
pub const PROP_SET_POWER_MODE: u8 = 0x00;
pub const PROP_RF_GET_TRANSITION: u8 = 0x14;

/// NCI RF protocols and interfaces.
pub const RF_PROTOCOL_T2T: u8 = 0x02;
pub const RF_PROTOCOL_ISODEP: u8 = 0x04;
pub const RF_INTERFACE_FRAME: u8 = 0x01;
pub const RF_INTERFACE_ISODEP: u8 = 0x02;

/// NCI status codes.
pub const STATUS_OK: u8 = 0x00;
pub const STATUS_SEMANTIC_ERROR: u8 = 0x06;

/// Type 2 Tag exchange results, as they arrive in the NCI DATA payload.
///
/// The payload is the tag's own response followed by one NCI status byte, so a
/// READ that the tag answers normally is 16 data bytes plus the status, while an
/// ACK or a NAK is a single byte plus the status. The length is what tells the
/// two apart: the first payload byte of a successful READ is data, not a result
/// code.
const T2T_READ_DATA_LEN: usize = 16;
const T2T_RESULT_LEN: usize = 1;
pub const T2T_ACK: u8 = 0x0A;
pub const T2T_NAK_ARBITER: u8 = 0x03;

/// NCI RF technologies.
pub const RF_TECH_NFCA_PASSIVE_POLL: u8 = 0x00;

/// The largest UID the reader will accept from a discovery notification.
pub const MAX_UID_SIZE: usize = 10;

/// One RF transition-table entry: `(id, offset, value)`.
pub struct RfTransition {
    pub id: u8,
    pub offset: u8,
    pub value: &'static [u8],
}

/// RF transition table uploaded and verified on every freshly initialised
/// PN7150 controller.
pub const RF_TRANSITIONS: &[RfTransition] = &[
    RfTransition {
        id: 0x04,
        offset: 0x35,
        value: &[0x90, 0x01, 0xf4, 0x01],
    },
    RfTransition {
        id: 0x06,
        offset: 0x44,
        value: &[0x01, 0x90, 0x03, 0x00],
    },
    RfTransition {
        id: 0x06,
        offset: 0x30,
        value: &[0xb0, 0x01, 0x10, 0x00],
    },
    RfTransition {
        id: 0x06,
        offset: 0x42,
        value: &[0x02, 0x00, 0xff, 0xff],
    },
    RfTransition {
        id: 0x06,
        offset: 0x3f,
        value: &[0x04],
    },
    RfTransition {
        id: 0x20,
        offset: 0x42,
        value: &[0x88, 0x00, 0xff, 0xff],
    },
    RfTransition {
        id: 0x22,
        offset: 0x44,
        value: &[0x23, 0x00],
    },
    RfTransition {
        id: 0x22,
        offset: 0x2d,
        value: &[0x50, 0x34, 0x0c, 0x00],
    },
    RfTransition {
        id: 0x32,
        offset: 0x42,
        value: &[0xf8, 0x00, 0xff, 0xff],
    },
    RfTransition {
        id: 0x34,
        offset: 0x2d,
        value: &[0x24, 0x37, 0x0c, 0x00],
    },
    RfTransition {
        id: 0x34,
        offset: 0x33,
        value: &[0x86, 0x80, 0x00, 0x70],
    },
    RfTransition {
        id: 0x34,
        offset: 0x44,
        value: &[0x22, 0x00],
    },
    RfTransition {
        id: 0x42,
        offset: 0x2d,
        value: &[0x15, 0x45, 0x0d, 0x00],
    },
    RfTransition {
        id: 0x46,
        offset: 0x44,
        value: &[0x22, 0x00],
    },
    RfTransition {
        id: 0x46,
        offset: 0x2d,
        value: &[0x05, 0x59, 0x0e, 0x00],
    },
    RfTransition {
        id: 0x44,
        offset: 0x42,
        value: &[0x88, 0x00, 0xff, 0xff],
    },
    RfTransition {
        id: 0x56,
        offset: 0x2d,
        value: &[0x05, 0x9f, 0x0c, 0x00],
    },
    RfTransition {
        id: 0x54,
        offset: 0x42,
        value: &[0x88, 0x00, 0xff, 0xff],
    },
    RfTransition {
        id: 0x0a,
        offset: 0x33,
        value: &[0x86, 0x80, 0x00, 0x70],
    },
];

/// One `(parameter ID, expected value)` pair written at init.
pub struct ConfigParam {
    pub id: u16,
    pub value: &'static [u8],
}

pub const INIT_PARAMS: &[ConfigParam] = &[
    ConfigParam {
        id: 0xA003,
        value: &[0x08],
    }, // CLOCK_SEL_CFG: 27.12 MHz crystal
    ConfigParam {
        id: 0xA00E,
        value: &[0x02, 0x09, 0x00],
    }, // PMU_CFG
    ConfigParam {
        id: 0xA040,
        value: &[0x01],
    }, // TAG_DETECTOR_CFG
];

/// Parameter ID `TAG_DETECTOR_CFG` (LPCD).
pub const PARAM_TAG_DETECTOR_CFG: u16 = 0xA040;
/// Parameter ID `TOTAL_DURATION` (the discovery poll period).
const PARAM_TOTAL_DURATION: u16 = 0x0000;
/// Parameter ID `RF_TRANSITION_CFG`.
const PARAM_RF_TRANSITION: u16 = 0xA00D;

// ------------------------------------------------------------------- types

/// An NCI packet header (3 bytes on the wire).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    /// Message Type (2 bits) | Packet Boundary Flag (1 bit) | Group ID (2 bits).
    pub mt_pbf_gid: u8,
    /// Opcode ID (6 bits) | NAD (2 bits).
    pub oid_nad: u8,
    pub length: u8,
}

impl Header {
    pub fn message_type(&self) -> u8 {
        (self.mt_pbf_gid >> MSG_TYPE_BIT) & 0x03
    }
}

/// A parsed NCI response or notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    /// The status byte of a command response; `STATUS_OK` for a notification,
    /// which carries no status.
    pub status: u8,
    pub payload: Vec<u8>,
}

/// The NFC protocol of a discovered tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Protocol(pub u8);

impl Protocol {
    pub const T2T: Protocol = Protocol(RF_PROTOCOL_T2T);
    pub const ISODEP: Protocol = Protocol(RF_PROTOCOL_ISODEP);
}

/// An NFC tag: its protocol and its UID (NFCID1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag {
    pub protocol: Protocol,
    pub id: Vec<u8>,
}

// ---------------------------------------------------------------- builders

/// Build an NCI header from its fields.
pub fn build_header(mt: u8, gid: u8, oid: u8, length: u8) -> Header {
    Header {
        mt_pbf_gid: ((mt & 0x03) << 5) | (gid & 0x0F),
        oid_nad: oid & 0x3F,
        length,
    }
}

/// Serialise a header plus payload into a complete NCI packet.
pub fn build_packet(header: Header, payload: &[u8]) -> Vec<u8> {
    let mut packet = Vec::with_capacity(3 + payload.len());
    packet.push(header.mt_pbf_gid);
    packet.push(header.oid_nad);
    packet.push(header.length);
    packet.extend_from_slice(payload);
    packet
}

/// Parse the 3-byte NCI header at the front of `data`.
///
/// Malformed frames report [`Error::Transient`] rather than a HAL failure so
/// callers log and retry instead of reinitialising the reader.
pub fn parse_header(data: &[u8]) -> Result<Header, Error> {
    if data.len() < 3 {
        return Err(Error::Transient);
    }
    Ok(Header {
        mt_pbf_gid: data[0],
        oid_nad: data[1],
        length: data[2],
    })
}

/// `CORE_RESET_CMD` with Reset Configuration (`0x01`).
pub fn build_core_reset() -> Vec<u8> {
    let header = build_header(MSG_TYPE_COMMAND, GROUP_CORE, CORE_RESET, 1);
    build_packet(header, &[0x01])
}

/// `CORE_INIT_CMD`.
pub fn build_core_init() -> Vec<u8> {
    let header = build_header(MSG_TYPE_COMMAND, GROUP_CORE, CORE_INIT, 0);
    build_packet(header, &[])
}

/// `RF_DISCOVER_CMD`: NFC-A passive poll.
pub fn build_rf_discover_cmd() -> Vec<u8> {
    let payload = [
        0x01, // Number of technologies
        RF_TECH_NFCA_PASSIVE_POLL,
        0x01, // Frequency = 1 (ignored by PN7150)
    ];
    let header = build_header(MSG_TYPE_COMMAND, GROUP_RF, RF_DISCOVER, payload.len() as u8);
    build_packet(header, &payload)
}

/// `RF_DISCOVER_MAP_CMD`: map T2T and ISO-DEP, both in poll mode.
pub fn build_rf_discover_map_cmd() -> Vec<u8> {
    let payload = [
        0x02,                // Number of mappings
        RF_PROTOCOL_T2T,     // T2T
        0x01,                // Mode = Poll
        RF_INTERFACE_FRAME,  // Frame interface for T2T
        RF_PROTOCOL_ISODEP,  // ISO-DEP
        0x01,                // Mode = Poll
        RF_INTERFACE_ISODEP, // ISO-DEP interface
    ];
    let header = build_header(
        MSG_TYPE_COMMAND,
        GROUP_RF,
        RF_DISCOVER_MAP,
        payload.len() as u8,
    );
    build_packet(header, &payload)
}

/// `RF_DEACTIVATE_CMD`, idle deactivation.
pub fn build_rf_deactivate_cmd() -> Vec<u8> {
    let header = build_header(MSG_TYPE_COMMAND, GROUP_RF, RF_DEACTIVATE, 1);
    build_packet(header, &[0x00])
}

/// `RF_DEACTIVATE_CMD`, deactivation to sleep (used to drop a selected tag).
pub fn build_rf_deactivate_sleep_cmd() -> [u8; 4] {
    [0x21, RF_DEACTIVATE, 0x01, 0x01]
}

/// `RF_DISCOVER_SELECT_CMD` for the given 1-based discovery ID.
pub fn build_rf_discover_select_cmd(index: u8, protocol: u8, interface: u8) -> [u8; 6] {
    [
        0x21,
        RF_DISCOVER_SELECT,
        0x03,
        index + 1, // RF Discovery ID is 1-based
        protocol,
        interface,
    ]
}

/// `CORE_SET_CONFIG_CMD` carrying one parameter TLV.
pub fn build_set_config_cmd(param_id: u16, value: &[u8]) -> Vec<u8> {
    let mut cmd = vec![
        0x20, // CMD | CORE
        CORE_SET_CONFIG,
        0x00, // length placeholder
        0x01, // number of parameters
        (param_id >> 8) as u8,
        (param_id & 0xFF) as u8,
        value.len() as u8,
    ];
    cmd.extend_from_slice(value);
    let length = (cmd.len() - 3) as u8;
    cmd[2] = length;
    cmd
}

/// `CORE_SET_CONFIG_CMD` uploading the whole RF transition table.
pub fn build_rf_transitions_cmd() -> Vec<u8> {
    let all: Vec<&RfTransition> = RF_TRANSITIONS.iter().collect();
    build_rf_transitions_cmd_for(&all)
}

/// `CORE_SET_CONFIG_CMD` uploading a subset of RF transition entries.
pub fn build_rf_transitions_cmd_for(transitions: &[&RfTransition]) -> Vec<u8> {
    let mut cmd = vec![
        0x20, // CMD | CORE
        CORE_SET_CONFIG,
        0x00, // length placeholder
        transitions.len() as u8,
    ];
    for t in transitions {
        cmd.push((PARAM_RF_TRANSITION >> 8) as u8);
        cmd.push((PARAM_RF_TRANSITION & 0xFF) as u8);
        cmd.push(2 + t.value.len() as u8); // Transition ID + offset + value
        cmd.push(t.id);
        cmd.push(t.offset);
        cmd.extend_from_slice(t.value);
    }
    let length = (cmd.len() - 3) as u8;
    cmd[2] = length;
    cmd
}

/// `CORE_SET_CONFIG_CMD` for `TOTAL_DURATION` (the discovery poll period).
///
/// Uses a one-byte parameter ID (`0x00`), unlike the two-byte proprietary IDs
/// in the init parameter commands, producing a 5-byte payload (count + id +
/// len + 2 value bytes).
pub fn build_set_total_duration_cmd(poll_period_ms: u16) -> Vec<u8> {
    let payload = [
        0x01,                          // Number of parameter TLVs
        PARAM_TOTAL_DURATION as u8,    // Parameter ID
        0x02,                          // Parameter length
        (poll_period_ms & 0xFF) as u8, // LSB
        (poll_period_ms >> 8) as u8,   // MSB
    ];
    let header = build_header(
        MSG_TYPE_COMMAND,
        GROUP_CORE,
        CORE_SET_CONFIG,
        payload.len() as u8,
    );
    build_packet(header, &payload)
}

/// `CORE_GET_CONFIG_CMD` for one parameter (two-byte proprietary ID).
pub fn build_core_get_config_cmd(param_id: u16) -> [u8; 6] {
    [
        0x20, // CMD | CORE
        CORE_GET_CONFIG,
        0x03, // length: number + two-byte ID
        0x01, // number of parameters
        (param_id >> 8) as u8,
        (param_id & 0xFF) as u8,
    ]
}

/// Proprietary `RF_GET_TRANSITION_CMD`.
pub fn build_rf_get_transition_cmd(id: u8, offset: u8) -> [u8; 5] {
    [0x2F, PROP_RF_GET_TRANSITION, 0x02, id, offset]
}

/// One NCI DATA packet on connection 0.
pub fn build_data_packet(payload: &[u8]) -> Vec<u8> {
    let mut packet = Vec::with_capacity(3 + payload.len());
    packet.push(MSG_TYPE_DATA << MSG_TYPE_BIT);
    packet.push(0); // Connection ID
    packet.push(payload.len() as u8);
    packet.extend_from_slice(payload);
    packet
}

/// Type 2 Tag READ: `0x30` then the block number (4 bytes per block).
pub fn build_t2t_read_cmd(address: u16) -> [u8; 2] {
    [0x30, (address >> 2) as u8]
}

/// Type 2 Tag WRITE: `0xA2`, the block number and exactly four data bytes.
///
/// Always emits a fixed six-byte command: a short payload is zero-padded and a
/// long one is truncated to four bytes.
pub fn build_t2t_write_cmd(address: u16, data: &[u8]) -> [u8; 6] {
    let mut cmd = [0u8; 6];
    cmd[0] = 0xA2;
    cmd[1] = (address >> 2) as u8;
    let n = data.len().min(4);
    cmd[2..2 + n].copy_from_slice(&data[..n]);
    cmd
}

// ---------------------------------------------------------------- parsers

/// Parse a response/notification, splitting off the status byte.
///
/// A command response carries a status byte first; a notification does not.
pub fn parse_response(data: &[u8]) -> Result<Response, Error> {
    let header = parse_header(data)?;
    if data.len() < 3 + header.length as usize {
        return Err(Error::Transient);
    }
    if header.message_type() == MSG_TYPE_RESPONSE {
        if header.length < 1 {
            return Err(Error::Transient);
        }
        let end = 3 + header.length as usize;
        return Ok(Response {
            status: data[3],
            payload: data[4..end].to_vec(),
        });
    }
    let end = 3 + header.length as usize;
    Ok(Response {
        status: STATUS_OK,
        payload: data[3..end].to_vec(),
    })
}

/// Whether a response reports success.
pub fn is_success(resp: &Response) -> bool {
    resp.status == STATUS_OK
}

/// Extract the tag UID from an `RF_INTF_ACTIVATED_NTF`.
///
/// Malformed frames report [`Error::Transient`].
pub fn parse_rf_intf_activated_ntf(data: &[u8]) -> Result<Tag, Error> {
    if data.len() < 10 {
        return Err(Error::Transient);
    }
    let protocol = Protocol(data[5]);
    let tech = data[6];
    match protocol.0 {
        RF_PROTOCOL_T2T | RF_PROTOCOL_ISODEP => {}
        _ => return Err(Error::Transient),
    }
    if tech == RF_TECH_NFCA_PASSIVE_POLL {
        let tech_params_len = data[9] as usize;
        if data.len() < 10 + tech_params_len {
            return Err(Error::Transient);
        }
        // NFC-A tech params: SENS_RES (2) + NFCID1 Len (1) + NFCID1 + …
        if tech_params_len < 3 {
            return Err(Error::Transient);
        }
        let nfcid1_len = data[12] as usize;
        if nfcid1_len == 0
            || nfcid1_len > MAX_UID_SIZE
            || 3 + nfcid1_len > tech_params_len
            || data.len() < 13 + nfcid1_len
        {
            return Err(Error::Transient);
        }
        return Ok(Tag {
            protocol,
            id: data[13..13 + nfcid1_len].to_vec(),
        });
    }
    Err(Error::Transient)
}

/// Extract the tag from an `RF_DISCOVER_NTF`.
///
/// Validates the frame's length byte against the buffer and checks that the
/// UID length is non-zero and within `MAX_UID_SIZE`.
pub fn parse_rf_discover_tag(resp: &[u8]) -> Result<Tag, Error> {
    if resp.len() < 11 || resp.len() != resp[2] as usize + 3 {
        return Err(Error::Hal);
    }
    let uid_len = resp[9] as usize;
    if uid_len == 0 || uid_len > MAX_UID_SIZE || 10 + uid_len >= resp.len() {
        return Err(Error::Hal);
    }
    Ok(Tag {
        protocol: Protocol(resp[4]),
        id: resp[10..10 + uid_len].to_vec(),
    })
}

/// Turn the DATA payload of a Type 2 Tag READ into the 16 bytes the tag
/// returned.
///
/// A READ the tag answers carries 16 data bytes plus a trailing status byte; an
/// ACK or a NAK is a single byte plus the same trailing status. The length is
/// therefore what separates a refusal from data. Testing `payload[0]` on its own
/// treats the first data byte as a result code, which for a battery STATUS0 read
/// is the pack voltage low byte, so every frame whose voltage ended in `0x03`
/// was discarded as an arbiter NAK.
pub fn parse_t2t_read_payload(payload: &[u8]) -> Result<Vec<u8>, Error> {
    match payload.len() {
        n if n == T2T_RESULT_LEN + 1 => {
            if payload[0] == T2T_NAK_ARBITER {
                Err(Error::ArbiterBusy)
            } else {
                Err(Error::Hal)
            }
        }
        n if n == T2T_READ_DATA_LEN + 1 => {
            if payload[T2T_READ_DATA_LEN] != STATUS_OK {
                return Err(Error::Hal);
            }
            Ok(payload[..T2T_READ_DATA_LEN].to_vec())
        }
        _ => Err(Error::Hal),
    }
}

/// Parse an ISO-DEP DATA response into its APDU bytes (produced by
/// [`crate::hal::Pn7150::exchange_apdu`]).
pub fn parse_apdu_data(resp: &[u8]) -> Result<Vec<u8>, Error> {
    if resp.len() < 5 || resp[0] != 0 || resp[1] != 0 || resp[2] as usize != resp.len() - 3 {
        return Err(Error::Hal);
    }
    Ok(resp[3..].to_vec())
}

/// Whether an `RF_DEACTIVATE_RSP` started an asynchronous deactivation whose
/// notification must be consumed.
///
/// A semantic error is accepted because the controller is already idle; no new
/// transition (and therefore no matching notification) was started.
pub fn classify_rf_deactivate_response(resp: &Response) -> Result<bool, Error> {
    if is_success(resp) {
        return Ok(true);
    }
    if resp.status == STATUS_SEMANTIC_ERROR {
        return Ok(false);
    }
    Err(Error::Hal)
}

#[cfg(test)]
#[path = "../tests/unit/codec.rs"]
mod tests;
