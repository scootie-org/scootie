//! Hand-rolled protobuf-wire-compatible codec for the uplink v1 cloud protocol.
//!
//! Only protobuf wire primitives are used: varint tags (wire type 0),
//! length-delimited strings/bytes (wire type 2), and skipping of unknown
//! fields using wire types 0, 1, 2 and 5. The wire layout is defined in
//! the shared uplink v1 protocol contract; no generated protobuf runtime is involved.

use std::io::{Read, Write};

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;

pub const ENVELOPE_VERSION: u32 = 1;
/// Inner payloads larger than this are zlib-compressed.
pub const COMPRESS_THRESHOLD: usize = 256;
/// Bit 0 of the envelope flags field marks a zlib-compressed payload.
pub const FLAG_ZLIB: u32 = 1;
/// Receivers reject decompressed payloads above 2 MiB.
pub const MAX_PAYLOAD: usize = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum FrameType {
    State = 1,
    Delta = 2,
    EventBatch = 3,
    Command = 4,
    CommandResponse = 5,
    Keepalive = 6,
    Ack = 7,
    HistoryBatch = 8,
    HistoryAck = 9,
}

impl FrameType {
    pub fn from_u32(value: u32) -> Option<FrameType> {
        Some(match value {
            1 => FrameType::State,
            2 => FrameType::Delta,
            3 => FrameType::EventBatch,
            4 => FrameType::Command,
            5 => FrameType::CommandResponse,
            6 => FrameType::Keepalive,
            7 => FrameType::Ack,
            8 => FrameType::HistoryBatch,
            9 => FrameType::HistoryAck,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Envelope {
    pub version: u32,
    pub frame_type: FrameType,
    pub flags: u32,
    pub ack: u64,
    pub ts_ms: u64,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Field {
    pub key: String,
    pub value: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hash {
    pub name: String,
    pub fields: Vec<Field>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub hashes: Vec<Hash>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Removed {
    pub hash: String,
    pub field: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Delta {
    pub changes: Vec<Hash>,
    pub removed: Vec<Removed>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Event {
    pub id: u64,
    pub name: String,
    pub data: Vec<Field>,
    pub ts_ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EventBatch {
    pub events: Vec<Event>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Command {
    pub request_id: String,
    pub command: String,
    pub params_json: Vec<u8>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandResponse {
    pub request_id: String,
    pub status: String,
    pub error: String,
    pub data_json: Vec<u8>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HistoryBatch {
    pub start_cursor: u64,
    /// Concatenated 55-byte little-endian history records.
    pub records: Vec<u8>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HistoryAck {
    pub end_cursor: u64,
}

// ---------------------------------------------------------------- wire writer

fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn write_tag(out: &mut Vec<u8>, field: u32, wire: u8) {
    write_varint(out, ((field as u64) << 3) | wire as u64);
}

fn write_uint(out: &mut Vec<u8>, field: u32, value: u64) {
    if value != 0 {
        write_tag(out, field, 0);
        write_varint(out, value);
    }
}

fn write_bytes(out: &mut Vec<u8>, field: u32, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    write_tag(out, field, 2);
    write_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn write_string(out: &mut Vec<u8>, field: u32, value: &str) {
    write_bytes(out, field, value.as_bytes());
}

fn write_message(out: &mut Vec<u8>, field: u32, body: &[u8]) {
    write_bytes(out, field, body);
}

// ---------------------------------------------------------------- wire reader

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Reader<'a> {
        Reader { data, pos: 0 }
    }

    fn done(&self) -> bool {
        self.pos >= self.data.len()
    }

    fn read_varint(&mut self) -> Result<u64, String> {
        let mut value: u64 = 0;
        let mut shift = 0u32;
        loop {
            if self.pos >= self.data.len() {
                return Err("truncated varint".to_string());
            }
            let byte = self.data[self.pos];
            self.pos += 1;
            if shift >= 64 || (shift == 63 && byte > 1) {
                return Err("varint overflow".to_string());
            }
            value |= ((byte & 0x7f) as u64) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
            shift += 7;
        }
    }

    fn read_tag(&mut self) -> Result<Option<(u32, u8)>, String> {
        if self.done() {
            return Ok(None);
        }
        let tag = self.read_varint()?;
        let field = tag >> 3;
        if field == 0 || field > 0x1fff_ffff {
            return Err(format!("invalid protobuf field number {field}"));
        }
        let wire = (tag & 0x7) as u8;
        Ok(Some((field as u32, wire)))
    }

    fn read_bytes(&mut self) -> Result<&'a [u8], String> {
        let len = self.read_varint()? as usize;
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| "length overflow".to_string())?;
        if end > self.data.len() {
            return Err("truncated length-delimited field".to_string());
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_string(&mut self) -> Result<String, String> {
        let bytes = self.read_bytes()?;
        std::str::from_utf8(bytes)
            .map(str::to_string)
            .map_err(|e| format!("invalid utf-8 string: {e}"))
    }

    fn skip(&mut self, wire: u8) -> Result<(), String> {
        match wire {
            0 => {
                self.read_varint()?;
            }
            1 => {
                if self.pos + 8 > self.data.len() {
                    return Err("truncated fixed64 field".to_string());
                }
                self.pos += 8;
            }
            2 => {
                self.read_bytes()?;
            }
            5 => {
                if self.pos + 4 > self.data.len() {
                    return Err("truncated fixed32 field".to_string());
                }
                self.pos += 4;
            }
            other => return Err(format!("unsupported protobuf wire type {other}")),
        }
        Ok(())
    }
}

fn expect_wire(field: u32, wire: u8, wanted: u8) -> Result<(), String> {
    if wire == wanted {
        Ok(())
    } else {
        Err(format!(
            "field {field} has wire type {wire}, expected {wanted}"
        ))
    }
}

// ----------------------------------------------------------------- compression

fn compress_zlib(payload: &[u8]) -> Result<Vec<u8>, String> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(payload)
        .map_err(|e| format!("zlib compress: {e}"))?;
    encoder
        .finish()
        .map_err(|e| format!("zlib compress finish: {e}"))
}

fn decompress_zlib(data: &[u8]) -> Result<Vec<u8>, String> {
    let decoder = ZlibDecoder::new(data);
    let mut limited = decoder.take((MAX_PAYLOAD as u64) + 1);
    let mut out = Vec::new();
    limited
        .read_to_end(&mut out)
        .map_err(|e| format!("zlib decompress: {e}"))?;
    if out.len() > MAX_PAYLOAD {
        return Err(format!(
            "decompressed payload exceeds {MAX_PAYLOAD} byte limit"
        ));
    }
    Ok(out)
}

// -------------------------------------------------------------- envelope codec

pub fn encode_envelope(env: &Envelope) -> Vec<u8> {
    let mut out = Vec::new();
    write_uint(&mut out, 1, env.version as u64);
    write_uint(&mut out, 2, env.frame_type as u64);
    write_uint(&mut out, 3, env.flags as u64);
    write_uint(&mut out, 4, env.ack);
    write_uint(&mut out, 5, env.ts_ms);
    write_bytes(&mut out, 6, &env.data);
    out
}

pub fn decode_envelope(bytes: &[u8]) -> Result<Envelope, String> {
    let mut r = Reader::new(bytes);
    let mut version = 0u32;
    let mut frame_type: Option<FrameType> = None;
    let mut flags = 0u32;
    let mut ack = 0u64;
    let mut ts_ms = 0u64;
    let mut data = Vec::new();
    while let Some((field, wire)) = r.read_tag()? {
        match field {
            1 => {
                expect_wire(field, wire, 0)?;
                let value = r.read_varint()?;
                version =
                    u32::try_from(value).map_err(|_| "envelope version overflow".to_string())?;
            }
            2 => {
                expect_wire(field, wire, 0)?;
                let value = u32::try_from(r.read_varint()?)
                    .map_err(|_| "envelope frame type overflow".to_string())?;
                frame_type = Some(
                    FrameType::from_u32(value)
                        .ok_or_else(|| format!("unknown frame type {value}"))?,
                );
            }
            3 => {
                expect_wire(field, wire, 0)?;
                let value = r.read_varint()?;
                flags = u32::try_from(value).map_err(|_| "envelope flags overflow".to_string())?;
            }
            4 => {
                expect_wire(field, wire, 0)?;
                ack = r.read_varint()?;
            }
            5 => {
                expect_wire(field, wire, 0)?;
                ts_ms = r.read_varint()?;
            }
            6 => {
                expect_wire(field, wire, 2)?;
                data = r.read_bytes()?.to_vec();
            }
            _ => r.skip(wire)?,
        }
    }
    let frame_type = frame_type.ok_or_else(|| "envelope has no frame type".to_string())?;
    Ok(Envelope {
        version,
        frame_type,
        flags,
        ack,
        ts_ms,
        data,
    })
}

/// Encode an envelope, zlib-compressing the inner message when it is larger
/// than [`COMPRESS_THRESHOLD`].
pub fn encode_frame(frame_type: FrameType, ack: u64, ts_ms: u64, inner: &[u8]) -> Vec<u8> {
    let (flags, data) = if inner.len() > COMPRESS_THRESHOLD {
        // Compression of a valid inner message cannot fail in practice; keep
        // the fallback uncompressed rather than panicking on an I/O error.
        match compress_zlib(inner) {
            Ok(compressed) => (FLAG_ZLIB, compressed),
            Err(_) => (0, inner.to_vec()),
        }
    } else {
        (0, inner.to_vec())
    };
    encode_envelope(&Envelope {
        version: ENVELOPE_VERSION,
        frame_type,
        flags,
        ack,
        ts_ms,
        data,
    })
}

/// Decode an envelope and return it with the decompressed inner payload.
/// Rejects payloads above the 2 MiB decompressed limit and zlib bombs.
pub fn decode_frame(bytes: &[u8]) -> Result<(Envelope, Vec<u8>), String> {
    let env = decode_envelope(bytes)?;
    if env.flags & FLAG_ZLIB != 0 {
        let inner = decompress_zlib(&env.data)?;
        Ok((env, inner))
    } else {
        if env.data.len() > MAX_PAYLOAD {
            return Err(format!("payload exceeds {MAX_PAYLOAD} byte limit"));
        }
        let inner = env.data.clone();
        Ok((env, inner))
    }
}

// ----------------------------------------------------------------- basic types

pub fn encode_field(field: &Field) -> Vec<u8> {
    let mut out = Vec::new();
    write_string(&mut out, 1, &field.key);
    write_string(&mut out, 2, &field.value);
    out
}

pub fn decode_field(bytes: &[u8]) -> Result<Field, String> {
    let mut r = Reader::new(bytes);
    let mut field = Field::default();
    while let Some((number, wire)) = r.read_tag()? {
        match number {
            1 => {
                expect_wire(number, wire, 2)?;
                field.key = r.read_string()?;
            }
            2 => {
                expect_wire(number, wire, 2)?;
                field.value = r.read_string()?;
            }
            _ => r.skip(wire)?,
        }
    }
    Ok(field)
}

fn encode_hash(hash: &Hash) -> Vec<u8> {
    let mut out = Vec::new();
    write_string(&mut out, 1, &hash.name);
    for field in &hash.fields {
        write_message(&mut out, 2, &encode_field(field));
    }
    out
}

fn decode_hash(bytes: &[u8]) -> Result<Hash, String> {
    let mut r = Reader::new(bytes);
    let mut hash = Hash::default();
    while let Some((field, wire)) = r.read_tag()? {
        match field {
            1 => {
                expect_wire(field, wire, 2)?;
                hash.name = r.read_string()?;
            }
            2 => {
                expect_wire(field, wire, 2)?;
                hash.fields.push(decode_field(r.read_bytes()?)?);
            }
            _ => r.skip(wire)?,
        }
    }
    Ok(hash)
}

pub fn encode_state(state: &State) -> Vec<u8> {
    let mut out = Vec::new();
    for hash in &state.hashes {
        write_message(&mut out, 1, &encode_hash(hash));
    }
    out
}

pub fn decode_state(bytes: &[u8]) -> Result<State, String> {
    let mut r = Reader::new(bytes);
    let mut state = State::default();
    while let Some((field, wire)) = r.read_tag()? {
        match field {
            1 => {
                expect_wire(field, wire, 2)?;
                state.hashes.push(decode_hash(r.read_bytes()?)?);
            }
            _ => r.skip(wire)?,
        }
    }
    Ok(state)
}

fn encode_removed(removed: &Removed) -> Vec<u8> {
    let mut out = Vec::new();
    write_string(&mut out, 1, &removed.hash);
    write_string(&mut out, 2, &removed.field);
    out
}

fn decode_removed(bytes: &[u8]) -> Result<Removed, String> {
    let mut r = Reader::new(bytes);
    let mut removed = Removed::default();
    while let Some((field, wire)) = r.read_tag()? {
        match field {
            1 => {
                expect_wire(field, wire, 2)?;
                removed.hash = r.read_string()?;
            }
            2 => {
                expect_wire(field, wire, 2)?;
                removed.field = r.read_string()?;
            }
            _ => r.skip(wire)?,
        }
    }
    Ok(removed)
}

pub fn encode_delta(delta: &Delta) -> Vec<u8> {
    let mut out = Vec::new();
    for hash in &delta.changes {
        write_message(&mut out, 1, &encode_hash(hash));
    }
    for removed in &delta.removed {
        write_message(&mut out, 2, &encode_removed(removed));
    }
    out
}

pub fn decode_delta(bytes: &[u8]) -> Result<Delta, String> {
    let mut r = Reader::new(bytes);
    let mut delta = Delta::default();
    while let Some((field, wire)) = r.read_tag()? {
        match field {
            1 => {
                expect_wire(field, wire, 2)?;
                delta.changes.push(decode_hash(r.read_bytes()?)?);
            }
            2 => {
                expect_wire(field, wire, 2)?;
                delta.removed.push(decode_removed(r.read_bytes()?)?);
            }
            _ => r.skip(wire)?,
        }
    }
    Ok(delta)
}

pub fn encode_event(event: &Event) -> Vec<u8> {
    let mut out = Vec::new();
    write_uint(&mut out, 1, event.id);
    write_string(&mut out, 2, &event.name);
    for field in &event.data {
        write_message(&mut out, 3, &encode_field(field));
    }
    write_uint(&mut out, 4, event.ts_ms);
    out
}

pub fn decode_event(bytes: &[u8]) -> Result<Event, String> {
    let mut r = Reader::new(bytes);
    let mut event = Event::default();
    while let Some((field, wire)) = r.read_tag()? {
        match field {
            1 => {
                expect_wire(field, wire, 0)?;
                event.id = r.read_varint()?;
            }
            2 => {
                expect_wire(field, wire, 2)?;
                event.name = r.read_string()?;
            }
            3 => {
                expect_wire(field, wire, 2)?;
                event.data.push(decode_field(r.read_bytes()?)?);
            }
            4 => {
                expect_wire(field, wire, 0)?;
                event.ts_ms = r.read_varint()?;
            }
            _ => r.skip(wire)?,
        }
    }
    Ok(event)
}

pub fn encode_event_batch(batch: &EventBatch) -> Vec<u8> {
    let mut out = Vec::new();
    for event in &batch.events {
        write_message(&mut out, 1, &encode_event(event));
    }
    out
}

pub fn decode_event_batch(bytes: &[u8]) -> Result<EventBatch, String> {
    let mut r = Reader::new(bytes);
    let mut batch = EventBatch::default();
    while let Some((field, wire)) = r.read_tag()? {
        match field {
            1 => {
                expect_wire(field, wire, 2)?;
                batch.events.push(decode_event(r.read_bytes()?)?);
            }
            _ => r.skip(wire)?,
        }
    }
    Ok(batch)
}

pub fn encode_command(command: &Command) -> Vec<u8> {
    let mut out = Vec::new();
    write_string(&mut out, 1, &command.request_id);
    write_string(&mut out, 2, &command.command);
    write_bytes(&mut out, 3, &command.params_json);
    out
}

pub fn decode_command(bytes: &[u8]) -> Result<Command, String> {
    let mut r = Reader::new(bytes);
    let mut command = Command::default();
    while let Some((field, wire)) = r.read_tag()? {
        match field {
            1 => {
                expect_wire(field, wire, 2)?;
                command.request_id = r.read_string()?;
            }
            2 => {
                expect_wire(field, wire, 2)?;
                command.command = r.read_string()?;
            }
            3 => {
                expect_wire(field, wire, 2)?;
                command.params_json = r.read_bytes()?.to_vec();
            }
            _ => r.skip(wire)?,
        }
    }
    Ok(command)
}

pub fn encode_command_response(response: &CommandResponse) -> Vec<u8> {
    let mut out = Vec::new();
    write_string(&mut out, 1, &response.request_id);
    write_string(&mut out, 2, &response.status);
    write_string(&mut out, 3, &response.error);
    write_bytes(&mut out, 4, &response.data_json);
    out
}

pub fn decode_command_response(bytes: &[u8]) -> Result<CommandResponse, String> {
    let mut r = Reader::new(bytes);
    let mut response = CommandResponse::default();
    while let Some((field, wire)) = r.read_tag()? {
        match field {
            1 => {
                expect_wire(field, wire, 2)?;
                response.request_id = r.read_string()?;
            }
            2 => {
                expect_wire(field, wire, 2)?;
                response.status = r.read_string()?;
            }
            3 => {
                expect_wire(field, wire, 2)?;
                response.error = r.read_string()?;
            }
            4 => {
                expect_wire(field, wire, 2)?;
                response.data_json = r.read_bytes()?.to_vec();
            }
            _ => r.skip(wire)?,
        }
    }
    Ok(response)
}

/// HistoryBatch inner payload: `start_cursor u64 LE + count u16 LE +
/// count * 55 record bytes` (shared contract, batches <= 128 records).
pub fn encode_history_batch(batch: &HistoryBatch) -> Vec<u8> {
    let count = (batch.records.len() / crate::history::RECORD_LEN).min(u16::MAX as usize) as u16;
    let mut out = Vec::with_capacity(10 + count as usize * crate::history::RECORD_LEN);
    out.extend_from_slice(&batch.start_cursor.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&batch.records[..count as usize * crate::history::RECORD_LEN]);
    out
}

pub fn decode_history_batch(bytes: &[u8]) -> Result<HistoryBatch, String> {
    if bytes.len() < 10 {
        return Err("history batch payload too short".to_string());
    }
    let start_cursor = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
    let count = u16::from_le_bytes(bytes[8..10].try_into().unwrap()) as usize;
    let expected = 10 + count * crate::history::RECORD_LEN;
    if bytes.len() != expected {
        return Err(format!(
            "history batch length {} does not match count {count} (want {expected})",
            bytes.len()
        ));
    }
    Ok(HistoryBatch {
        start_cursor,
        records: bytes[10..].to_vec(),
    })
}

/// HistoryAck payload: `end_cursor u64 LE`.
pub fn encode_history_ack(ack: &HistoryAck) -> Vec<u8> {
    ack.end_cursor.to_le_bytes().to_vec()
}

pub fn decode_history_ack(bytes: &[u8]) -> Result<HistoryAck, String> {
    if bytes.len() != 8 {
        return Err(format!(
            "history ack payload must be 8 bytes, got {}",
            bytes.len()
        ));
    }
    Ok(HistoryAck {
        end_cursor: u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
    })
}

#[cfg(test)]
#[path = "../tests/unit/codec.rs"]
mod tests;
