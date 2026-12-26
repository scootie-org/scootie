//! Lossless record-level storage for SMGC v1 `geocoder.bin` payloads.
//!
//! `SCRGEO1\0` is a raw, self-describing pack: a 160-byte header, a
//! `SCRGIDX1` record index, and row payloads concatenated in index order.
//! Rows are sorted by `(kind, key)` where kind is 1 = place, 2 = alias, 3 =
//! street, 4 = house. Keys are content-derived and stable across unrelated
//! updates, so unchanged places/streets/houses keep identical row bytes and
//! hashes across map releases.
//!
//! ```text
//! Header (160 B, little-endian):
//!   magic[8] "SCRGEO1\0" | version u32 = 1 | flags u32 = 0
//!   place_count u64 | alias_count u64 | street_count u64 | house_count u64
//!   index_offset u64 | index_len u64 | rows_offset u64 | rows_len u64
//!   root_hash [32] | index_sha256 [32]
//!   smgc_flags u32 | smgc_reserved u32 | reserved [8] = 0
//! Index (`SCRGIDX1`, raw varints) grouped by row kind 1..=4:
//!   count varint | first key u64 | key deltas varints |
//!   content hashes (8-byte LE truncated SHA-256 of payload) |
//!   first offset varint | offset deltas varints | payload lengths varints
//! Rows: place/alias/street/house payloads.
//! ```
//!
//! House row keys are 64-bit stable hashes of `(street key, housenumber)`.
//! Each House row stores a stable 32-bit street reference (low 32 bits of the
//! street key, collision-resolved deterministically), housenumber, and
//! absolute coordinates (compact packed lat_e5/lon_e5, or absolute e6).
//! Materialization deterministically recomputes each street's centroid e5 and
//! SMGC relative/absolute house encoding from these rows, without depending on
//! Python's centroid-dependent raw blob bytes.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::pack::stable_key;
use crate::patch::{GeocoderRowPatch, GEOCODER_ROW_MODE_RAW, GEOCODER_ROW_MODE_XOR};
use crate::stream::{sha256_file, IndexFileWriter, StreamIndexIter};
use crate::FormatError;

pub const GEOCODER_PACK_MAGIC: &[u8; 8] = b"SCRGEO1\0";
pub const GEOCODER_PACK_VERSION: u32 = 1;
pub const GEOCODER_PACK_HEADER_LEN: usize = 160;
pub const GEOCODER_INDEX_MAGIC: &[u8; 8] = b"SCRGIDX1";
pub const GEOCODER_INDEX_VERSION: u32 = 1;

const MAX_ROW_LEN: usize = 64 * 1024 * 1024;
const MAX_ROWS: usize = 1_000_000_000;
const SMGC_HEADER_LEN: usize = 64;
const SMGC_PLACE_SIZE: usize = 32;
const SMGC_ALIAS_SIZE: usize = 16;
const SMGC_STREET_SIZE: usize = 36;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum GeocoderRecordKind {
    Place = 1,
    Alias = 2,
    Street = 3,
    House = 4,
}

impl GeocoderRecordKind {
    pub const ALL: [GeocoderRecordKind; 4] = [
        GeocoderRecordKind::Place,
        GeocoderRecordKind::Alias,
        GeocoderRecordKind::Street,
        GeocoderRecordKind::House,
    ];

    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Place),
            2 => Some(Self::Alias),
            3 => Some(Self::Street),
            4 => Some(Self::House),
            _ => None,
        }
    }

    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn index(self) -> usize {
        self as usize - 1
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GeocoderRecordCounts {
    pub place: u64,
    pub alias: u64,
    pub street: u64,
    pub house: u64,
}

impl GeocoderRecordCounts {
    pub fn from_records(records: &[GeocoderRecord]) -> Self {
        let mut counts = Self::default();
        for record in records {
            match record.kind {
                GeocoderRecordKind::Place => counts.place += 1,
                GeocoderRecordKind::Alias => counts.alias += 1,
                GeocoderRecordKind::Street => counts.street += 1,
                GeocoderRecordKind::House => counts.house += 1,
            }
        }
        counts
    }

    pub fn total(&self) -> u64 {
        self.place + self.alias + self.street + self.house
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeocoderRecord {
    pub kind: GeocoderRecordKind,
    pub key: u64,
    pub payload: Vec<u8>,
}

impl GeocoderRecord {
    pub fn new(kind: GeocoderRecordKind, key: u64, payload: Vec<u8>) -> Self {
        Self { kind, key, payload }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceRow {
    pub name: String,
    pub admin_level: u8,
    pub flags: u8,
    pub population: u32,
    pub address_count: u32,
    pub lat_e6: i32,
    pub lon_e6: i32,
    /// Order among places with equal `(population, street_count, norm, name)`.
    pub tie_rank: u32,
    /// Alias row keys in original per-place insertion order.
    pub alias_keys: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AliasRow {
    pub place_key: u64,
    pub norm: String,
    pub display: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreetRow {
    pub place_id: u32,
    pub norm: String,
    pub display: String,
    pub postcode: String,
    pub reserved1: u8,
    pub reserved2: u16,
    pub lat_e6: i32,
    pub lon_e6: i32,
    /// Order among streets with equal `(norm, postcode, display)`.
    pub tie_rank: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HouseCoord {
    /// Canonical absolute coordinate at 1e-5 degree resolution.
    RelativeE5 {
        lat_e5: i32,
        lon_e5: i32,
    },
    AbsoluteE6 {
        lat_e6: i32,
        lon_e6: i32,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HouseRow {
    /// Stable 32-bit street reference (low 32 bits of the street key,
    /// deterministically collision-resolved over sorted street keys).
    pub street_ref: u32,
    pub housenumber: String,
    pub coord: HouseCoord,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeocoderPackHeader {
    pub place_count: u64,
    pub alias_count: u64,
    pub street_count: u64,
    pub house_count: u64,
    pub index_offset: u64,
    pub index_len: u64,
    pub rows_offset: u64,
    pub rows_len: u64,
    pub root_hash: [u8; 32],
    pub index_sha256: [u8; 32],
    pub smgc_flags: u32,
    pub smgc_reserved: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeocoderPackSummary {
    pub file_len: u64,
    pub root_hash: [u8; 32],
    pub file_sha256: [u8; 32],
    pub index_sha256: [u8; 32],
    pub counts: GeocoderRecordCounts,
    pub smgc_flags: u32,
    pub smgc_reserved: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeocoderIndexEntry {
    pub kind: GeocoderRecordKind,
    pub key: u64,
    pub content_hash: u64,
    /// Offset relative to `rows_offset`.
    pub offset: u64,
    pub len: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GeocoderPackConfig {
    pub smgc_flags: u32,
    pub smgc_reserved: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeocoderPackDiff {
    pub puts: Vec<GeocoderRecord>,
    pub deletes: Vec<(GeocoderRecordKind, u64)>,
    pub old_summary: GeocoderPackSummary,
    pub new_summary: GeocoderPackSummary,
}

fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn put_fixed(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

fn row_content_hash(payload: &[u8]) -> u64 {
    let digest = sha256(payload);
    u64::from_le_bytes(digest[..8].try_into().unwrap())
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], FormatError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| FormatError::new("geocoder pack length overflow"))?;
        if end > self.data.len() {
            return Err(FormatError::new("truncated geocoder pack"));
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, FormatError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, FormatError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Result<u32, FormatError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn i32(&mut self) -> Result<i32, FormatError> {
        Ok(self.u32()? as i32)
    }

    fn u64_le(&mut self) -> Result<u64, FormatError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn bytes32(&mut self) -> Result<[u8; 32], FormatError> {
        self.take(32)?
            .try_into()
            .map_err(|_| FormatError::new("truncated 32-byte value"))
    }

    fn varint(&mut self) -> Result<u64, FormatError> {
        let mut value = 0u64;
        let mut shift = 0u32;
        for i in 0..10 {
            let byte = self.u8()?;
            if i == 9 && byte > 1 {
                return Err(FormatError::new("geocoder varint overflow"));
            }
            if i > 0 && byte == 0 {
                return Err(FormatError::new("geocoder non-minimal varint"));
            }
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
            shift += 7;
        }
        Err(FormatError::new("geocoder varint too long"))
    }

    fn finish(&self) -> Result<(), FormatError> {
        if self.pos == self.data.len() {
            Ok(())
        } else {
            Err(FormatError::new("trailing bytes in geocoder row"))
        }
    }
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u8(out: &mut Vec<u8>, value: u8) {
    out.push(value);
}

fn put_len_u32(out: &mut Vec<u8>, len: usize) -> Result<(), FormatError> {
    let len = u32::try_from(len).map_err(|_| FormatError::new("geocoder row string too long"))?;
    put_u32(out, len);
    Ok(())
}

fn put_bytes_u32(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), FormatError> {
    put_len_u32(out, bytes.len())?;
    out.extend_from_slice(bytes);
    Ok(())
}

fn read_string(c: &mut Cursor<'_>, label: &str) -> Result<String, FormatError> {
    let len = usize::try_from(c.u32()?)
        .map_err(|_| FormatError::new(format!("geocoder {label} length overflow")))?;
    let bytes = c.take(len)?;
    std::str::from_utf8(bytes)
        .map(|s| s.to_string())
        .map_err(|_| FormatError::new(format!("geocoder {label} is not UTF-8")))
}

pub fn encode_place_row(row: &PlaceRow) -> Result<Vec<u8>, FormatError> {
    if row.alias_keys.len() > u32::MAX as usize {
        return Err(FormatError::new("too many place aliases"));
    }
    let mut out = Vec::new();
    put_bytes_u32(&mut out, row.name.as_bytes())?;
    put_u8(&mut out, row.admin_level);
    put_u8(&mut out, row.flags);
    put_u32(&mut out, row.population);
    put_u32(&mut out, row.address_count);
    put_u32(&mut out, row.lat_e6 as u32);
    put_u32(&mut out, row.lon_e6 as u32);
    put_u32(&mut out, row.tie_rank);
    put_u32(&mut out, row.alias_keys.len() as u32);
    for key in &row.alias_keys {
        put_fixed(&mut out, *key);
    }
    Ok(out)
}

pub fn decode_place_row(bytes: &[u8]) -> Result<PlaceRow, FormatError> {
    let mut c = Cursor::new(bytes);
    let name = read_string(&mut c, "place name")?;
    let admin_level = c.u8()?;
    let flags = c.u8()?;
    let population = c.u32()?;
    let address_count = c.u32()?;
    let lat_e6 = c.i32()?;
    let lon_e6 = c.i32()?;
    let tie_rank = c.u32()?;
    let alias_count = c.u32()? as usize;
    if alias_count > MAX_ROWS {
        return Err(FormatError::new("too many place aliases"));
    }
    if alias_count.saturating_mul(8) > c.remaining() {
        return Err(FormatError::new("place alias list exceeds row"));
    }
    let mut alias_keys = Vec::with_capacity(alias_count);
    for _ in 0..alias_count {
        alias_keys.push(c.u64_le()?);
    }
    c.finish()?;
    Ok(PlaceRow {
        name,
        admin_level,
        flags,
        population,
        address_count,
        lat_e6,
        lon_e6,
        tie_rank,
        alias_keys,
    })
}

pub fn encode_alias_row(row: &AliasRow) -> Result<Vec<u8>, FormatError> {
    let mut out = Vec::new();
    put_fixed(&mut out, row.place_key);
    put_bytes_u32(&mut out, row.norm.as_bytes())?;
    put_bytes_u32(&mut out, row.display.as_bytes())?;
    Ok(out)
}

pub fn decode_alias_row(bytes: &[u8]) -> Result<AliasRow, FormatError> {
    let mut c = Cursor::new(bytes);
    let place_key = c.u64_le()?;
    let norm = read_string(&mut c, "alias norm")?;
    let display = read_string(&mut c, "alias display")?;
    c.finish()?;
    Ok(AliasRow {
        place_key,
        norm,
        display,
    })
}

fn put_str_varint(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), FormatError> {
    put_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
    Ok(())
}

fn read_str_varint(c: &mut Cursor<'_>, label: &str) -> Result<String, FormatError> {
    let len = usize::try_from(c.varint()?)
        .map_err(|_| FormatError::new(format!("geocoder {label} length overflow")))?;
    if len > MAX_ROW_LEN {
        return Err(FormatError::new(format!("geocoder {label} too long")));
    }
    let bytes = c.take(len)?;
    std::str::from_utf8(bytes)
        .map(|s| s.to_string())
        .map_err(|_| FormatError::new(format!("geocoder {label} is not UTF-8")))
}

pub fn encode_street_row(row: &StreetRow) -> Result<Vec<u8>, FormatError> {
    let norm_override = row.norm != normalize_name(&row.display);
    let mut flags = 0u8;
    if row.reserved1 != 0 {
        flags |= 1;
    }
    if row.reserved2 != 0 {
        flags |= 2;
    }
    if norm_override {
        flags |= 4;
    }
    let mut out = Vec::new();
    put_u32(&mut out, row.place_id);
    put_u8(&mut out, flags);
    put_str_varint(&mut out, row.display.as_bytes())?;
    put_str_varint(&mut out, row.postcode.as_bytes())?;
    put_u32(&mut out, row.lat_e6 as u32);
    put_u32(&mut out, row.lon_e6 as u32);
    put_varint(&mut out, row.tie_rank as u64);
    if row.reserved1 != 0 {
        put_u8(&mut out, row.reserved1);
    }
    if row.reserved2 != 0 {
        put_u16(&mut out, row.reserved2);
    }
    if norm_override {
        put_str_varint(&mut out, row.norm.as_bytes())?;
    }
    Ok(out)
}

pub fn decode_street_row(bytes: &[u8]) -> Result<StreetRow, FormatError> {
    let mut c = Cursor::new(bytes);
    let place_id = c.u32()?;
    let flags = c.u8()?;
    if flags & !7 != 0 {
        return Err(FormatError::new("street row reserved flags are set"));
    }
    let display = read_str_varint(&mut c, "street display")?;
    let postcode = read_str_varint(&mut c, "street postcode")?;
    let lat_e6 = c.i32()?;
    let lon_e6 = c.i32()?;
    let tie_rank =
        u32::try_from(c.varint()?).map_err(|_| FormatError::new("street tie rank overflow"))?;
    let reserved1 = if flags & 1 != 0 { c.u8()? } else { 0 };
    let reserved2 = if flags & 2 != 0 { c.u16()? } else { 0 };
    let norm = if flags & 4 != 0 {
        read_str_varint(&mut c, "street norm")?
    } else {
        normalize_name(&display)
    };
    c.finish()?;
    Ok(StreetRow {
        place_id,
        norm,
        display,
        postcode,
        reserved1,
        reserved2,
        lat_e6,
        lon_e6,
        tie_rank,
    })
}

pub fn encode_house_row(row: &HouseRow) -> Result<Vec<u8>, FormatError> {
    let hn = row.housenumber.as_bytes();
    if hn.is_empty() || hn.len() > 127 {
        return Err(FormatError::new("house number length out of range"));
    }
    let mut out = Vec::new();
    put_u32(&mut out, row.street_ref);
    match row.coord {
        HouseCoord::RelativeE5 { lat_e5, lon_e5 }
            if (-8_388_608..=8_388_607).contains(&lat_e5)
                && (-8_388_608..=8_388_607).contains(&lon_e5) =>
        {
            out.push(hn.len() as u8);
            out.extend_from_slice(hn);
            let lat_bits = (lat_e5 as u32) & 0x00ff_ffff;
            let lon_bits = (lon_e5 as u32) & 0x00ff_ffff;
            out.extend_from_slice(&lat_bits.to_le_bytes()[..3]);
            out.extend_from_slice(&lon_bits.to_le_bytes()[..3]);
        }
        HouseCoord::RelativeE5 { lat_e5, lon_e5 } => {
            out.push(0x80 | hn.len() as u8);
            out.extend_from_slice(hn);
            out.push(0);
            put_u32(&mut out, lat_e5 as u32);
            put_u32(&mut out, lon_e5 as u32);
        }
        HouseCoord::AbsoluteE6 { lat_e6, lon_e6 } => {
            out.push(0x80 | hn.len() as u8);
            out.extend_from_slice(hn);
            out.push(1);
            put_u32(&mut out, lat_e6 as u32);
            put_u32(&mut out, lon_e6 as u32);
        }
    }
    Ok(out)
}

pub fn decode_house_row(bytes: &[u8]) -> Result<HouseRow, FormatError> {
    let mut c = Cursor::new(bytes);
    let street_ref = c.u32()?;
    let header = c.u8()?;
    let extended = header & 0x80 != 0;
    let hn_len = (header & 0x7f) as usize;
    if hn_len == 0 {
        return Err(FormatError::new("empty house number"));
    }
    let hn_bytes = c.take(hn_len)?;
    let housenumber = std::str::from_utf8(hn_bytes)
        .map_err(|_| FormatError::new("house number is not UTF-8"))?
        .to_string();
    let coord = if extended {
        let mode = c.u8()?;
        match mode {
            0 => HouseCoord::RelativeE5 {
                lat_e5: c.i32()?,
                lon_e5: c.i32()?,
            },
            1 => HouseCoord::AbsoluteE6 {
                lat_e6: c.i32()?,
                lon_e6: c.i32()?,
            },
            _ => return Err(FormatError::new("invalid house row coordinate mode")),
        }
    } else {
        let b = c.take(6)?;
        let lat_bits = u32::from(b[0]) | (u32::from(b[1]) << 8) | (u32::from(b[2]) << 16);
        let lon_bits = u32::from(b[3]) | (u32::from(b[4]) << 8) | (u32::from(b[5]) << 16);
        let sign_extend = |v: u32| -> i32 {
            if v & 0x0080_0000 != 0 {
                (v | 0xff00_0000) as i32
            } else {
                v as i32
            }
        };
        HouseCoord::RelativeE5 {
            lat_e5: sign_extend(lat_bits),
            lon_e5: sign_extend(lon_bits),
        }
    };
    c.finish()?;
    Ok(HouseRow {
        street_ref,
        housenumber,
        coord,
    })
}

fn encode_geocoder_index(entries: &[GeocoderIndexEntry]) -> Result<Vec<u8>, FormatError> {
    if entries.len() > MAX_ROWS {
        return Err(FormatError::new("too many geocoder index entries"));
    }
    let mut previous: Option<(u8, u64)> = None;
    for entry in entries {
        let order = (entry.kind.as_u8(), entry.key);
        if let Some(prev) = previous {
            if order == prev {
                return Err(FormatError::new("duplicate geocoder index entry"));
            }
            if order < prev {
                return Err(FormatError::new("geocoder index entries are not sorted"));
            }
        }
        previous = Some(order);
        if entry.len == 0 || entry.len as usize > MAX_ROW_LEN {
            return Err(FormatError::new("geocoder index entry has invalid length"));
        }
    }
    let mut out = Vec::new();
    out.extend_from_slice(GEOCODER_INDEX_MAGIC);
    out.extend_from_slice(&GEOCODER_INDEX_VERSION.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    put_fixed(&mut out, entries.len() as u64);
    let mut pos = 0usize;
    for kind in GeocoderRecordKind::ALL {
        let start = pos;
        while pos < entries.len() && entries[pos].kind == kind {
            pos += 1;
        }
        let group = &entries[start..pos];
        put_varint(&mut out, group.len() as u64);
        if group.is_empty() {
            continue;
        }
        put_fixed(&mut out, group[0].key);
        let mut prev_key = group[0].key;
        for entry in &group[1..] {
            let delta = entry
                .key
                .checked_sub(prev_key)
                .filter(|d| *d != 0)
                .ok_or_else(|| FormatError::new("geocoder index keys are not sorted"))?;
            put_varint(&mut out, delta);
            prev_key = entry.key;
        }
        for entry in group {
            put_fixed(&mut out, entry.content_hash);
        }
        put_varint(&mut out, group[0].offset);
        let mut prev_offset = group[0].offset;
        for entry in &group[1..] {
            let delta = entry
                .offset
                .checked_sub(prev_offset)
                .filter(|d| *d != 0)
                .ok_or_else(|| FormatError::new("geocoder index offsets are not increasing"))?;
            put_varint(&mut out, delta);
            prev_offset = entry.offset;
        }
        for entry in group {
            put_varint(&mut out, entry.len as u64);
        }
    }
    Ok(out)
}

fn decode_geocoder_index(bytes: &[u8]) -> Result<Vec<GeocoderIndexEntry>, FormatError> {
    let mut c = Cursor::new(bytes);
    if c.take(8)? != GEOCODER_INDEX_MAGIC {
        return Err(FormatError::new("invalid geocoder index magic"));
    }
    if c.u32()? != GEOCODER_INDEX_VERSION {
        return Err(FormatError::new("unsupported geocoder index version"));
    }
    if c.u32()? != 0 {
        return Err(FormatError::new("geocoder index flags must be zero"));
    }
    let total = c.u64_le()?;
    if total > MAX_ROWS as u64 {
        return Err(FormatError::new("too many geocoder index entries"));
    }
    let mut entries = Vec::with_capacity((total as usize).min(1024));
    let mut counted = 0u64;
    for kind in GeocoderRecordKind::ALL {
        let count = usize::try_from(c.varint()?)
            .map_err(|_| FormatError::new("geocoder index kind count too long"))?;
        if count > MAX_ROWS {
            return Err(FormatError::new("too many geocoder index entries in kind"));
        }
        if count == 0 {
            continue;
        }
        let min_bytes = 7u64
            .checked_add(
                (count as u64)
                    .checked_mul(11)
                    .ok_or_else(|| FormatError::new("geocoder index entry count overflow"))?,
            )
            .ok_or_else(|| FormatError::new("geocoder index entry count overflow"))?;
        if min_bytes > c.remaining() as u64 {
            return Err(FormatError::new("geocoder index kind count exceeds table"));
        }
        let mut keys = Vec::with_capacity(count);
        let first = c.u64_le()?;
        keys.push(first);
        let mut prev = first;
        for _ in 1..count {
            let delta = c.varint()?;
            if delta == 0 {
                return Err(FormatError::new("duplicate geocoder index key"));
            }
            prev = prev
                .checked_add(delta)
                .ok_or_else(|| FormatError::new("geocoder index key overflow"))?;
            keys.push(prev);
        }
        let mut hashes = Vec::with_capacity(count);
        for _ in 0..count {
            hashes.push(c.u64_le()?);
        }
        let mut offsets = Vec::with_capacity(count);
        let first_offset = c.varint()?;
        offsets.push(first_offset);
        let mut prev_offset = first_offset;
        for _ in 1..count {
            let delta = c.varint()?;
            if delta == 0 {
                return Err(FormatError::new("duplicate geocoder index offset"));
            }
            prev_offset = prev_offset
                .checked_add(delta)
                .ok_or_else(|| FormatError::new("geocoder index offset overflow"))?;
            offsets.push(prev_offset);
        }
        for i in 0..count {
            let len = usize::try_from(c.varint()?)
                .map_err(|_| FormatError::new("geocoder index row length too long"))?;
            if len == 0 || len > MAX_ROW_LEN {
                return Err(FormatError::new("geocoder index row length out of range"));
            }
            offsets[i]
                .checked_add(len as u64)
                .ok_or_else(|| FormatError::new("geocoder index row extent overflow"))?;
            entries.push(GeocoderIndexEntry {
                kind,
                key: keys[i],
                content_hash: hashes[i],
                offset: offsets[i],
                len: len as u32,
            });
        }
        counted = counted
            .checked_add(count as u64)
            .ok_or_else(|| FormatError::new("geocoder index count overflow"))?;
    }
    if counted != total {
        return Err(FormatError::new("geocoder index entry count mismatch"));
    }
    c.finish()?;
    Ok(entries)
}

fn encode_header(header: &GeocoderPackHeader) -> [u8; GEOCODER_PACK_HEADER_LEN] {
    let mut out = Vec::with_capacity(GEOCODER_PACK_HEADER_LEN);
    out.extend_from_slice(GEOCODER_PACK_MAGIC);
    out.extend_from_slice(&GEOCODER_PACK_VERSION.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&header.place_count.to_le_bytes());
    out.extend_from_slice(&header.alias_count.to_le_bytes());
    out.extend_from_slice(&header.street_count.to_le_bytes());
    out.extend_from_slice(&header.house_count.to_le_bytes());
    out.extend_from_slice(&header.index_offset.to_le_bytes());
    out.extend_from_slice(&header.index_len.to_le_bytes());
    out.extend_from_slice(&header.rows_offset.to_le_bytes());
    out.extend_from_slice(&header.rows_len.to_le_bytes());
    out.extend_from_slice(&header.root_hash);
    out.extend_from_slice(&header.index_sha256);
    out.extend_from_slice(&header.smgc_flags.to_le_bytes());
    out.extend_from_slice(&header.smgc_reserved.to_le_bytes());
    out.extend_from_slice(&[0u8; 8]);
    debug_assert_eq!(out.len(), GEOCODER_PACK_HEADER_LEN);
    out.try_into().unwrap()
}

pub fn parse_geocoder_pack_header(data: &[u8]) -> Result<GeocoderPackHeader, FormatError> {
    if data.len() < GEOCODER_PACK_HEADER_LEN {
        return Err(FormatError::new("truncated geocoder pack header"));
    }
    let mut c = Cursor::new(&data[..GEOCODER_PACK_HEADER_LEN]);
    if c.take(8)? != GEOCODER_PACK_MAGIC {
        return Err(FormatError::new("invalid geocoder pack magic"));
    }
    if c.u32()? != GEOCODER_PACK_VERSION {
        return Err(FormatError::new("unsupported geocoder pack version"));
    }
    if c.u32()? != 0 {
        return Err(FormatError::new("geocoder pack flags must be zero"));
    }
    let place_count = c.u64_le()?;
    let alias_count = c.u64_le()?;
    let street_count = c.u64_le()?;
    let house_count = c.u64_le()?;
    let index_offset = c.u64_le()?;
    let index_len = c.u64_le()?;
    let rows_offset = c.u64_le()?;
    let rows_len = c.u64_le()?;
    let root_hash = c.bytes32()?;
    let index_sha256 = c.bytes32()?;
    let smgc_flags = c.u32()?;
    let smgc_reserved = c.u32()?;
    if c.take(8)?.iter().any(|&b| b != 0) {
        return Err(FormatError::new(
            "geocoder pack reserved bytes must be zero",
        ));
    }
    c.finish()?;
    let total = place_count
        .checked_add(alias_count)
        .and_then(|v| v.checked_add(street_count))
        .and_then(|v| v.checked_add(house_count))
        .ok_or_else(|| FormatError::new("geocoder pack count overflow"))?;
    if total > MAX_ROWS as u64 {
        return Err(FormatError::new("too many geocoder pack rows"));
    }
    if index_offset != GEOCODER_PACK_HEADER_LEN as u64 {
        return Err(FormatError::new("geocoder pack index offset mismatch"));
    }
    let expected_rows_offset = index_offset
        .checked_add(index_len)
        .ok_or_else(|| FormatError::new("geocoder pack index extent overflow"))?;
    if rows_offset != expected_rows_offset {
        return Err(FormatError::new("geocoder pack rows offset mismatch"));
    }
    rows_offset
        .checked_add(rows_len)
        .ok_or_else(|| FormatError::new("geocoder pack rows extent overflow"))?;
    Ok(GeocoderPackHeader {
        place_count,
        alias_count,
        street_count,
        house_count,
        index_offset,
        index_len,
        rows_offset,
        rows_len,
        root_hash,
        index_sha256,
        smgc_flags,
        smgc_reserved,
    })
}

pub fn encode_geocoder_row_pack(
    records: &[GeocoderRecord],
    config: &GeocoderPackConfig,
) -> Result<Vec<u8>, FormatError> {
    let mut sorted = records.to_vec();
    sorted.sort_by_key(|r| (r.kind.as_u8(), r.key));
    for pair in sorted.windows(2) {
        if pair[0].kind == pair[1].kind && pair[0].key == pair[1].key {
            return Err(FormatError::new(format!(
                "duplicate geocoder record kind={} key={}",
                pair[0].kind.as_u8(),
                pair[0].key
            )));
        }
    }
    let mut root_hasher = Sha256::new();
    let mut counts = GeocoderRecordCounts::default();
    let mut rows = Vec::new();
    let mut entries = Vec::with_capacity(sorted.len());
    for record in &sorted {
        if record.payload.is_empty() || record.payload.len() > MAX_ROW_LEN {
            return Err(FormatError::new("geocoder row length out of range"));
        }
        let offset = rows.len() as u64;
        let len =
            u32::try_from(record.payload.len()).map_err(|_| FormatError::new("row too long"))?;
        entries.push(GeocoderIndexEntry {
            kind: record.kind,
            key: record.key,
            content_hash: row_content_hash(&record.payload),
            offset,
            len,
        });
        rows.extend_from_slice(&record.payload);
        root_hasher.update([record.kind.as_u8()]);
        root_hasher.update(record.key.to_le_bytes());
        root_hasher.update((record.payload.len() as u32).to_le_bytes());
        root_hasher.update(&record.payload);
        match record.kind {
            GeocoderRecordKind::Place => counts.place += 1,
            GeocoderRecordKind::Alias => counts.alias += 1,
            GeocoderRecordKind::Street => counts.street += 1,
            GeocoderRecordKind::House => counts.house += 1,
        }
    }
    let index = encode_geocoder_index(&entries)?;
    let index_len = index.len() as u64;
    let rows_offset = (GEOCODER_PACK_HEADER_LEN as u64)
        .checked_add(index_len)
        .ok_or_else(|| FormatError::new("geocoder pack index extent overflow"))?;
    let header = GeocoderPackHeader {
        place_count: counts.place,
        alias_count: counts.alias,
        street_count: counts.street,
        house_count: counts.house,
        index_offset: GEOCODER_PACK_HEADER_LEN as u64,
        index_len,
        rows_offset,
        rows_len: rows.len() as u64,
        root_hash: root_hasher.finalize().into(),
        index_sha256: sha256(&index),
        smgc_flags: config.smgc_flags,
        smgc_reserved: config.smgc_reserved,
    };
    let mut out = Vec::with_capacity(GEOCODER_PACK_HEADER_LEN + index.len() + rows.len());
    out.extend_from_slice(&encode_header(&header));
    out.extend_from_slice(&index);
    out.extend_from_slice(&rows);
    Ok(out)
}

fn verify_full_layout(data: &[u8], header: &GeocoderPackHeader) -> Result<(), FormatError> {
    let expected_len = header
        .rows_offset
        .checked_add(header.rows_len)
        .ok_or_else(|| FormatError::new("geocoder pack length overflow"))?;
    if data.len() as u64 != expected_len {
        return Err(FormatError::new("geocoder pack length mismatch"));
    }
    Ok(())
}

fn decode_index_with_header(
    data: &[u8],
    header: &GeocoderPackHeader,
) -> Result<Vec<GeocoderIndexEntry>, FormatError> {
    let index_end = (header.index_offset as usize)
        .checked_add(header.index_len as usize)
        .ok_or_else(|| FormatError::new("geocoder pack index extent overflow"))?;
    let index_bytes = data
        .get(header.index_offset as usize..index_end)
        .ok_or_else(|| FormatError::new("geocoder pack index exceeds file"))?;
    if sha256(index_bytes) != header.index_sha256 {
        return Err(FormatError::new("geocoder pack index checksum mismatch"));
    }
    let entries = decode_geocoder_index(index_bytes)?;
    let expected_total = header
        .place_count
        .checked_add(header.alias_count)
        .and_then(|v| v.checked_add(header.street_count))
        .and_then(|v| v.checked_add(header.house_count))
        .ok_or_else(|| FormatError::new("geocoder pack count overflow"))?;
    if entries.len() as u64 != expected_total {
        return Err(FormatError::new("geocoder pack index entry count mismatch"));
    }
    let mut counts = GeocoderRecordCounts::default();
    for entry in &entries {
        match entry.kind {
            GeocoderRecordKind::Place => counts.place += 1,
            GeocoderRecordKind::Alias => counts.alias += 1,
            GeocoderRecordKind::Street => counts.street += 1,
            GeocoderRecordKind::House => counts.house += 1,
        }
    }
    if counts.place != header.place_count
        || counts.alias != header.alias_count
        || counts.street != header.street_count
        || counts.house != header.house_count
    {
        return Err(FormatError::new(
            "geocoder pack index counts mismatch header",
        ));
    }
    let mut expected_offset = 0u64;
    for entry in &entries {
        if entry.offset != expected_offset {
            return Err(FormatError::new(
                "geocoder pack row offsets are not contiguous",
            ));
        }
        expected_offset = expected_offset
            .checked_add(entry.len as u64)
            .ok_or_else(|| FormatError::new("geocoder pack row extent overflow"))?;
    }
    if expected_offset != header.rows_len {
        return Err(FormatError::new("geocoder pack rows length mismatch index"));
    }
    Ok(entries)
}

pub fn geocoder_pack_summary(data: &[u8]) -> Result<GeocoderPackSummary, FormatError> {
    let header = parse_geocoder_pack_header(data)?;
    verify_full_layout(data, &header)?;
    Ok(GeocoderPackSummary {
        file_len: data.len() as u64,
        root_hash: header.root_hash,
        file_sha256: sha256(data),
        index_sha256: header.index_sha256,
        counts: GeocoderRecordCounts {
            place: header.place_count,
            alias: header.alias_count,
            street: header.street_count,
            house: header.house_count,
        },
        smgc_flags: header.smgc_flags,
        smgc_reserved: header.smgc_reserved,
    })
}

pub fn geocoder_pack_index(data: &[u8]) -> Result<Vec<GeocoderIndexEntry>, FormatError> {
    let header = parse_geocoder_pack_header(data)?;
    verify_full_layout(data, &header)?;
    decode_index_with_header(data, &header)
}

pub fn geocoder_pack_row_bytes<'a>(
    data: &'a [u8],
    header: &GeocoderPackHeader,
    entry: &GeocoderIndexEntry,
) -> Result<&'a [u8], FormatError> {
    let start = header
        .rows_offset
        .checked_add(entry.offset)
        .ok_or_else(|| FormatError::new("geocoder row offset overflow"))?;
    let end = start
        .checked_add(entry.len as u64)
        .ok_or_else(|| FormatError::new("geocoder row extent overflow"))?;
    let rows_end = header
        .rows_offset
        .checked_add(header.rows_len)
        .ok_or_else(|| FormatError::new("geocoder rows extent overflow"))?;
    if end > rows_end {
        return Err(FormatError::new(
            "geocoder index entry exceeds rows section",
        ));
    }
    data.get(start as usize..end as usize)
        .ok_or_else(|| FormatError::new("geocoder row range exceeds pack"))
}

pub fn decode_geocoder_row_pack(
    data: &[u8],
) -> Result<(Vec<GeocoderRecord>, GeocoderPackSummary), FormatError> {
    let header = parse_geocoder_pack_header(data)?;
    verify_full_layout(data, &header)?;
    let entries = decode_index_with_header(data, &header)?;
    let mut records = Vec::with_capacity(entries.len());
    let mut root_hasher = Sha256::new();
    let mut counts = GeocoderRecordCounts::default();
    for entry in &entries {
        let payload = geocoder_pack_row_bytes(data, &header, entry)?;
        if row_content_hash(payload) != entry.content_hash {
            return Err(FormatError::new("geocoder row content hash mismatch"));
        }
        let record = GeocoderRecord {
            kind: entry.kind,
            key: entry.key,
            payload: payload.to_vec(),
        };
        if let Some(prev) = records.last() {
            let prev: &GeocoderRecord = prev;
            if (prev.kind.as_u8(), prev.key) >= (record.kind.as_u8(), record.key) {
                return Err(FormatError::new("geocoder row order is not sorted"));
            }
        }
        root_hasher.update([record.kind.as_u8()]);
        root_hasher.update(record.key.to_le_bytes());
        root_hasher.update((record.payload.len() as u32).to_le_bytes());
        root_hasher.update(&record.payload);
        match record.kind {
            GeocoderRecordKind::Place => counts.place += 1,
            GeocoderRecordKind::Alias => counts.alias += 1,
            GeocoderRecordKind::Street => counts.street += 1,
            GeocoderRecordKind::House => counts.house += 1,
        }
        records.push(record);
    }
    let root: [u8; 32] = root_hasher.finalize().into();
    if root != header.root_hash {
        return Err(FormatError::new("geocoder pack root hash mismatch"));
    }
    if counts.place != header.place_count
        || counts.alias != header.alias_count
        || counts.street != header.street_count
        || counts.house != header.house_count
    {
        return Err(FormatError::new("geocoder pack decoded counts mismatch"));
    }
    Ok((
        records,
        GeocoderPackSummary {
            file_len: data.len() as u64,
            root_hash: root,
            file_sha256: sha256(data),
            index_sha256: header.index_sha256,
            counts,
            smgc_flags: header.smgc_flags,
            smgc_reserved: header.smgc_reserved,
        },
    ))
}

pub fn diff_geocoder_packs(
    old_pack: &[u8],
    new_pack: &[u8],
) -> Result<GeocoderPackDiff, FormatError> {
    let (old_records, old_summary) = decode_geocoder_row_pack(old_pack)?;
    let (new_records, new_summary) = decode_geocoder_row_pack(new_pack)?;
    let mut puts = Vec::new();
    let mut deletes = Vec::new();
    let mut i = 0usize;
    let mut j = 0usize;
    while i < old_records.len() || j < new_records.len() {
        let old_key = old_records.get(i).map(|r| (r.kind.as_u8(), r.key));
        let new_key = new_records.get(j).map(|r| (r.kind.as_u8(), r.key));
        match (old_key, new_key) {
            (Some(a), Some(b)) if a == b => {
                if old_records[i].payload != new_records[j].payload {
                    puts.push(new_records[j].clone());
                }
                i += 1;
                j += 1;
            }
            (Some(a), Some(b)) if a < b => {
                deletes.push((old_records[i].kind, old_records[i].key));
                i += 1;
            }
            (Some(_), Some(_)) => {
                puts.push(new_records[j].clone());
                j += 1;
            }
            (Some(_), None) => {
                deletes.push((old_records[i].kind, old_records[i].key));
                i += 1;
            }
            (None, Some(_)) => {
                puts.push(new_records[j].clone());
                j += 1;
            }
            (None, None) => break,
        }
    }
    Ok(GeocoderPackDiff {
        puts,
        deletes,
        old_summary,
        new_summary,
    })
}

// ---------------------------------------------------------------------------
// SMGC v1 conversion and materialization

fn read_u16(data: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([data[off], data[off + 1]])
}

fn read_u32(data: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
}

fn read_i32(data: &[u8], off: usize) -> i32 {
    read_u32(data, off) as i32
}

const fn make_crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0usize;
        while j < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

static CRC32_TABLE: [u32; 256] = make_crc32_table();

fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        let idx = ((crc ^ byte as u32) & 0xFF) as usize;
        crc = CRC32_TABLE[idx] ^ (crc >> 8);
    }
    crc
}

fn crc32_ieee(data: &[u8]) -> u32 {
    !crc32_update(0xFFFF_FFFFu32, data)
}

fn fold_chars(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        match c {
            'Ä' | 'ä' => out.push_str("ae"),
            'Ö' | 'ö' => out.push_str("oe"),
            'Ü' | 'ü' => out.push_str("ue"),
            'ß' => out.push_str("ss"),
            'À' | 'à' | 'Á' | 'á' | 'Â' | 'â' | 'Ã' | 'ã' | 'Å' | 'å' => out.push('a'),
            'Ç' | 'ç' => out.push('c'),
            'È' | 'è' | 'É' | 'é' | 'Ê' | 'ê' | 'Ë' | 'ë' => out.push('e'),
            'Ì' | 'ì' | 'Í' | 'í' | 'Î' | 'î' | 'Ï' | 'ï' => out.push('i'),
            'Ñ' | 'ñ' => out.push('n'),
            'Ò' | 'ò' | 'Ó' | 'ó' | 'Ô' | 'ô' | 'Õ' | 'õ' | 'Ø' | 'ø' => out.push('o'),
            'Ù' | 'ù' | 'Ú' | 'ú' | 'Û' | 'û' => out.push('u'),
            'Ý' | 'ý' | 'Ÿ' | 'ÿ' => out.push('y'),
            'Œ' | 'œ' => out.push_str("oe"),
            'Æ' | 'æ' => out.push_str("ae"),
            c if c.is_alphanumeric() => {
                for lc in c.to_lowercase() {
                    out.push(lc);
                }
            }
            ' ' | '-' => out.push(c),
            _ => {}
        }
    }
    out
}

/// Mirrors `scootie-maps/build_geocoder.py::normalize()`.
pub fn normalize_name(name: &str) -> String {
    let mut r = fold_chars(name);
    r = r.replace("str ", "strasse ");
    if let Some(stem) = r.strip_suffix("str") {
        r = format!("{stem}strasse");
    }
    r = r.replace("pl ", "platz ");
    if let Some(stem) = r.strip_suffix("pl") {
        r = format!("{stem}platz");
    }
    r
}

fn truncate_utf8(bytes: &[u8], max_len: usize) -> &[u8] {
    if bytes.len() <= max_len {
        return bytes;
    }
    let slice = &bytes[..max_len];
    match std::str::from_utf8(slice) {
        Ok(_) => slice,
        Err(err) => &slice[..err.valid_up_to()],
    }
}

struct StringPool {
    buf: Vec<u8>,
    map: HashMap<Vec<u8>, (u32, u32)>,
}

impl StringPool {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            map: HashMap::new(),
        }
    }

    fn intern(&mut self, s: &str, max_len: usize) -> Result<(u32, u32), FormatError> {
        let raw = truncate_utf8(s.as_bytes(), max_len);
        if let Some(&pair) = self.map.get(raw) {
            return Ok(pair);
        }
        let off = u32::try_from(self.buf.len())
            .map_err(|_| FormatError::new("SMGC string pool exceeds u32"))?;
        let len =
            u32::try_from(raw.len()).map_err(|_| FormatError::new("SMGC string exceeds u32"))?;
        self.buf.extend_from_slice(raw);
        let pair = (off, len);
        self.map.insert(raw.to_vec(), pair);
        Ok(pair)
    }
}

fn alloc_unique_key(base: u64, used: &mut HashSet<u64>) -> u64 {
    if used.insert(base) {
        return base;
    }
    let mut counter = 1u64;
    loop {
        let key = stable_key(
            b"geo-key-collision",
            &[&base.to_le_bytes(), &counter.to_le_bytes()],
        );
        if used.insert(key) {
            return key;
        }
        counter += 1;
    }
}

fn assign_stable_ids<I: IntoIterator<Item = u64>>(keys: I, tag: &[u8]) -> HashMap<u64, u32> {
    let mut sorted: Vec<u64> = keys.into_iter().collect();
    sorted.sort_unstable();
    let mut used: HashSet<u32> = HashSet::new();
    let mut map = HashMap::with_capacity(sorted.len());
    for key in sorted {
        let mut id = key as u32;
        if used.contains(&id) {
            let mut n = 1u64;
            loop {
                let cand = stable_key(tag, &[&key.to_le_bytes(), &n.to_le_bytes()]) as u32;
                if used.insert(cand) {
                    id = cand;
                    break;
                }
                n += 1;
            }
        } else {
            used.insert(id);
        }
        map.insert(key, id);
    }
    map
}

fn place_key_base(name: &str, admin_level: u8, lat_e6: i32, lon_e6: i32) -> u64 {
    // Bucket coordinates at 0.05 degrees so small boundary centroid shifts do
    // not churn keys, while duplicate name+admin places stay distinct.
    let qlat = (lat_e6 as i64).div_euclid(50_000);
    let qlon = (lon_e6 as i64).div_euclid(50_000);
    stable_key(
        b"geo-place",
        &[
            name.as_bytes(),
            &[admin_level],
            &qlat.to_le_bytes(),
            &qlon.to_le_bytes(),
        ],
    )
}

fn read_pool_string(
    data: &[u8],
    strings_off: usize,
    strings_len: u32,
    off: u32,
    len: u32,
    label: &str,
    pool_offsets: &mut HashMap<Vec<u8>, u32>,
) -> Result<String, FormatError> {
    let start = (off as usize)
        .checked_add(strings_off)
        .ok_or_else(|| FormatError::new("SMGC string offset overflow"))?;
    let end = (off as usize)
        .checked_add(len as usize)
        .ok_or_else(|| FormatError::new("SMGC string length overflow"))?;
    if end > strings_len as usize || start + len as usize > data.len() {
        return Err(FormatError::new("SMGC string slice out of bounds"));
    }
    let bytes = &data[start..start + len as usize];
    let text = std::str::from_utf8(bytes)
        .map_err(|_| FormatError::new(format!("SMGC {label} is not UTF-8")))?
        .to_string();
    match pool_offsets.get(bytes) {
        Some(&prev) if prev != off => {
            return Err(FormatError::new(
                "SMGC string pool has duplicate interned string",
            ));
        }
        _ => {
            pool_offsets.entry(bytes.to_vec()).or_insert(off);
        }
    }
    Ok(text)
}

struct ParsedPlace {
    name: String,
    admin_level: u8,
    flags: u8,
    population: u32,
    address_count: u32,
    lat_e6: i32,
    lon_e6: i32,
    street_start: u32,
    street_count: u32,
}

struct ParsedHouse {
    hn: String,
    coord: HouseCoord,
}

struct ParsedStreet {
    norm: String,
    display: String,
    postcode: String,
    reserved1: u8,
    reserved2: u16,
    lat_e6: i32,
    lon_e6: i32,
    houses: Vec<ParsedHouse>,
}

fn recover_centroid_e5(coord_e6: i32, _raw_deltas: &[i32]) -> i64 {
    // Must match build_geocoder.py `_centroid_e5_from_e6` and the readers:
    // round half away from zero.
    let lo = i64::from(coord_e6.div_euclid(10));
    let rem = coord_e6.rem_euclid(10);
    if coord_e6 >= 0 {
        if rem >= 5 {
            lo + 1
        } else {
            lo
        }
    } else if rem > 5 {
        lo + 1
    } else {
        lo
    }
}

fn numeric_prefix(hn: &str) -> Option<(&str, &str)> {
    let end = hn.bytes().take_while(|b| b.is_ascii_digit()).count();
    if end == 0 {
        None
    } else {
        Some((&hn[..end], &hn[end..]))
    }
}

fn cmp_digit_strings(a: &str, b: &str) -> std::cmp::Ordering {
    let a = a.trim_start_matches('0');
    let b = b.trim_start_matches('0');
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

fn cmp_lowercase(a: &str, b: &str) -> std::cmp::Ordering {
    if a.is_ascii() && b.is_ascii() {
        return a
            .bytes()
            .map(|b| b.to_ascii_lowercase())
            .cmp(b.bytes().map(|b| b.to_ascii_lowercase()));
    }
    let mut ai = a.chars().flat_map(char::to_lowercase);
    let mut bi = b.chars().flat_map(char::to_lowercase);
    loop {
        match (ai.next(), bi.next()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(x), Some(y)) => match x.cmp(&y) {
                std::cmp::Ordering::Equal => {}
                other => return other,
            },
        }
    }
}

fn natural_hn_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    if a.is_ascii() && b.is_ascii() {
        let a = a.as_bytes();
        let b = b.as_bytes();
        let a_digits = a.iter().take_while(|c| c.is_ascii_digit()).count();
        let b_digits = b.iter().take_while(|c| c.is_ascii_digit()).count();
        return match (a_digits > 0, b_digits > 0) {
            (true, true) => {
                let (a_num, a_suffix) = a.split_at(a_digits);
                let (b_num, b_suffix) = b.split_at(b_digits);
                let a_num = a_num
                    .iter()
                    .position(|c| *c != b'0')
                    .map_or(&a_num[a_num.len()..], |i| &a_num[i..]);
                let b_num = b_num
                    .iter()
                    .position(|c| *c != b'0')
                    .map_or(&b_num[b_num.len()..], |i| &b_num[i..]);
                a_num
                    .len()
                    .cmp(&b_num.len())
                    .then_with(|| a_num.cmp(b_num))
                    .then_with(|| {
                        a_suffix
                            .iter()
                            .map(|c| c.to_ascii_lowercase())
                            .cmp(b_suffix.iter().map(|c| c.to_ascii_lowercase()))
                    })
                    .then_with(|| a.cmp(b))
            }
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            (false, false) => a
                .iter()
                .map(|c| c.to_ascii_lowercase())
                .cmp(b.iter().map(|c| c.to_ascii_lowercase()))
                .then_with(|| a.cmp(b)),
        };
    }
    match (numeric_prefix(a), numeric_prefix(b)) {
        (Some((na, sa)), Some((nb, sb))) => cmp_digit_strings(na, nb)
            .then_with(|| cmp_lowercase(sa, sb))
            .then_with(|| a.cmp(b)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => cmp_lowercase(a, b).then_with(|| a.cmp(b)),
    }
}

fn decode_blob_varint(blob: &[u8], pos: &mut usize) -> Result<u64, FormatError> {
    let mut value = 0u64;
    let mut shift = 0u32;
    for i in 0..10 {
        if *pos >= blob.len() {
            return Err(FormatError::new("truncated house blob varint"));
        }
        let byte = blob[*pos];
        *pos += 1;
        if i == 9 && byte > 1 {
            return Err(FormatError::new("house blob varint overflow"));
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
    }
    Err(FormatError::new("house blob varint too long"))
}

fn parse_house_blob(
    blob: &[u8],
    lat_e6: i32,
    lon_e6: i32,
) -> Result<Vec<ParsedHouse>, FormatError> {
    if blob.is_empty() {
        return Ok(Vec::new());
    }
    let mut pos = 0usize;
    let count = decode_blob_varint(blob, &mut pos)?;
    if count > MAX_ROWS as u64 {
        return Err(FormatError::new("too many house entries"));
    }
    if count.saturating_mul(6) > (blob.len() - pos) as u64 {
        return Err(FormatError::new("house blob count exceeds payload"));
    }
    let mut raw: Vec<(String, bool, i32, i32)> = Vec::with_capacity(count as usize);
    for _ in 0..count {
        if pos >= blob.len() {
            return Err(FormatError::new("truncated house entry"));
        }
        let hdr = blob[pos];
        pos += 1;
        let is_abs = hdr & 0x80 != 0;
        let hlen = (hdr & 0x7f) as usize;
        if hlen == 0 {
            return Err(FormatError::new("empty SMGC house number"));
        }
        if pos + hlen > blob.len() {
            return Err(FormatError::new("truncated house number"));
        }
        let hn = std::str::from_utf8(&blob[pos..pos + hlen])
            .map_err(|_| FormatError::new("SMGC house number is not UTF-8"))?
            .to_string();
        pos += hlen;
        if is_abs {
            if pos + 8 > blob.len() {
                return Err(FormatError::new("truncated absolute house coordinates"));
            }
            let la = read_i32(blob, pos);
            let lo = read_i32(blob, pos + 4);
            pos += 8;
            raw.push((hn, true, la, lo));
        } else {
            if pos + 4 > blob.len() {
                return Err(FormatError::new("truncated relative house coordinates"));
            }
            let dlat = i16::from_le_bytes([blob[pos], blob[pos + 1]]) as i32;
            let dlon = i16::from_le_bytes([blob[pos + 2], blob[pos + 3]]) as i32;
            pos += 4;
            raw.push((hn, false, dlat, dlon));
        }
    }
    if pos != blob.len() {
        return Err(FormatError::new("trailing bytes in SMGC house blob"));
    }
    let raw_lats: Vec<i32> = raw
        .iter()
        .filter(|(_, abs, _, _)| !abs)
        .map(|(_, _, lat, _)| *lat)
        .collect();
    let raw_lons: Vec<i32> = raw
        .iter()
        .filter(|(_, abs, _, _)| !abs)
        .map(|(_, _, _, lon)| *lon)
        .collect();
    let c_lat_e5 = recover_centroid_e5(lat_e6, &raw_lats);
    let c_lon_e5 = recover_centroid_e5(lon_e6, &raw_lons);
    let mut out = Vec::with_capacity(raw.len());
    for (hn, is_abs, a, b) in raw {
        let coord = if is_abs {
            HouseCoord::AbsoluteE6 {
                lat_e6: a,
                lon_e6: b,
            }
        } else {
            HouseCoord::RelativeE5 {
                lat_e5: i32::try_from(c_lat_e5 + i64::from(a))
                    .map_err(|_| FormatError::new("house latitude out of range"))?,
                lon_e5: i32::try_from(c_lon_e5 + i64::from(b))
                    .map_err(|_| FormatError::new("house longitude out of range"))?,
            }
        };
        if let Some(prev) = out.last() {
            let prev: &ParsedHouse = prev;
            if natural_hn_cmp(&prev.hn, &hn) != std::cmp::Ordering::Less {
                return Err(FormatError::new(
                    "SMGC house blob is not strictly naturally sorted",
                ));
            }
        }
        out.push(ParsedHouse { hn, coord });
    }
    Ok(out)
}

struct ParsedAlias {
    norm: String,
    display: String,
    place_idx: u32,
    norm_off: u32,
    disp_off: u32,
}

struct ParsedSmgc {
    flags: u32,
    reserved: u32,
    strings: Vec<u8>,
    places: Vec<ParsedPlace>,
    streets: Vec<ParsedStreet>,
    aliases: Vec<ParsedAlias>,
}

fn parse_smgc_for_conversion(data: &[u8]) -> Result<ParsedSmgc, FormatError> {
    if data.len() < SMGC_HEADER_LEN {
        return Err(FormatError::new("SMGC header truncated"));
    }
    if &data[0..4] != b"SMGC" {
        return Err(FormatError::new("SMGC bad magic"));
    }
    let version = read_u32(data, 4);
    if version != 1 {
        return Err(FormatError::new(format!(
            "SMGC unsupported version {version}"
        )));
    }
    let flags = read_u32(data, 8);
    let expected_crc = read_u32(data, 12);
    let actual_crc = crc32_ieee(&data[SMGC_HEADER_LEN..]);
    if actual_crc != expected_crc {
        return Err(FormatError::new("SMGC CRC32 mismatch"));
    }
    let place_count = read_u32(data, 16) as usize;
    let alias_count = read_u32(data, 20) as usize;
    let street_count = read_u32(data, 24) as usize;
    let address_count = read_u32(data, 28);
    let strings_off = read_u32(data, 32) as usize;
    let strings_len = read_u32(data, 36);
    let places_off = read_u32(data, 40) as usize;
    let aliases_off = read_u32(data, 44) as usize;
    let streets_off = read_u32(data, 48) as usize;
    let houses_off = read_u32(data, 52) as usize;
    let houses_len = read_u32(data, 56) as usize;
    let reserved = read_u32(data, 60);

    if strings_off != SMGC_HEADER_LEN {
        return Err(FormatError::new(
            "SMGC strings section must start at byte 64",
        ));
    }
    let strings_end = strings_off
        .checked_add(strings_len as usize)
        .ok_or_else(|| FormatError::new("SMGC strings range overflow"))?;
    let pad_len = (4 - (strings_len as usize % 4)) % 4;
    if places_off
        != strings_end
            .checked_add(pad_len)
            .ok_or_else(|| FormatError::new("SMGC padding overflow"))?
    {
        return Err(FormatError::new("SMGC non-canonical string padding"));
    }
    if data
        .get(strings_end..places_off)
        .map(|p| p.iter().any(|&b| b != 0))
        .unwrap_or(true)
    {
        return Err(FormatError::new("SMGC string padding must be zero bytes"));
    }
    let place_bytes = place_count
        .checked_mul(SMGC_PLACE_SIZE)
        .ok_or_else(|| FormatError::new("SMGC place count overflow"))?;
    let alias_bytes = alias_count
        .checked_mul(SMGC_ALIAS_SIZE)
        .ok_or_else(|| FormatError::new("SMGC alias count overflow"))?;
    let street_bytes = street_count
        .checked_mul(SMGC_STREET_SIZE)
        .ok_or_else(|| FormatError::new("SMGC street count overflow"))?;
    let places_end = places_off
        .checked_add(place_bytes)
        .ok_or_else(|| FormatError::new("SMGC places range overflow"))?;
    if places_end != aliases_off {
        return Err(FormatError::new(
            "SMGC places/aliases sections are not contiguous",
        ));
    }
    let aliases_end = aliases_off
        .checked_add(alias_bytes)
        .ok_or_else(|| FormatError::new("SMGC aliases range overflow"))?;
    if aliases_end != streets_off {
        return Err(FormatError::new(
            "SMGC aliases/streets sections are not contiguous",
        ));
    }
    let streets_end = streets_off
        .checked_add(street_bytes)
        .ok_or_else(|| FormatError::new("SMGC streets range overflow"))?;
    if streets_end != houses_off {
        return Err(FormatError::new(
            "SMGC streets/houses sections are not contiguous",
        ));
    }
    let houses_end = houses_off
        .checked_add(houses_len)
        .ok_or_else(|| FormatError::new("SMGC houses range overflow"))?;
    if houses_end != data.len() {
        return Err(FormatError::new("SMGC houses section does not end at EOF"));
    }

    let mut pool_offsets: HashMap<Vec<u8>, u32> = HashMap::new();
    let mut places = Vec::with_capacity(place_count);
    for i in 0..place_count {
        let o = places_off + i * SMGC_PLACE_SIZE;
        let name_off = read_u32(data, o);
        let name_len = read_u16(data, o + 4) as u32;
        let name = read_pool_string(
            data,
            strings_off,
            strings_len,
            name_off,
            name_len,
            "place name",
            &mut pool_offsets,
        )?;
        places.push(ParsedPlace {
            name,
            admin_level: data[o + 6],
            flags: data[o + 7],
            population: read_u32(data, o + 8),
            address_count: read_u32(data, o + 12),
            lat_e6: read_i32(data, o + 16),
            lon_e6: read_i32(data, o + 20),
            street_start: read_u32(data, o + 24),
            street_count: read_u32(data, o + 28),
        });
    }

    let mut streets = Vec::with_capacity(street_count);
    let mut expected_house_off = 0usize;
    for i in 0..street_count {
        let o = streets_off + i * SMGC_STREET_SIZE;
        let norm_off = read_u32(data, o);
        let norm_len = read_u16(data, o + 4) as u32;
        let disp_len = read_u16(data, o + 6) as u32;
        let disp_off = read_u32(data, o + 8);
        let pc_off = read_u32(data, o + 12);
        let pc_len = data[o + 16] as u32;
        let norm = read_pool_string(
            data,
            strings_off,
            strings_len,
            norm_off,
            norm_len,
            "street norm",
            &mut pool_offsets,
        )?;
        let display = read_pool_string(
            data,
            strings_off,
            strings_len,
            disp_off,
            disp_len,
            "street display",
            &mut pool_offsets,
        )?;
        let postcode = read_pool_string(
            data,
            strings_off,
            strings_len,
            pc_off,
            pc_len,
            "street postcode",
            &mut pool_offsets,
        )?;
        let hn_off = read_u32(data, o + 28) as usize;
        let hn_len = read_u32(data, o + 32) as usize;
        let blob_end = hn_off
            .checked_add(hn_len)
            .filter(|&end| end <= houses_len)
            .ok_or_else(|| FormatError::new("SMGC street house blob out of bounds"))?;
        if hn_len == 0 {
            if hn_off != 0 {
                return Err(FormatError::new(
                    "SMGC empty house blob must have offset zero",
                ));
            }
        } else {
            if hn_off != expected_house_off {
                return Err(FormatError::new(
                    "SMGC house blobs are not contiguous in street order",
                ));
            }
            expected_house_off = blob_end;
        }
        let lat_e6 = read_i32(data, o + 20);
        let lon_e6 = read_i32(data, o + 24);
        let blob = &data[houses_off + hn_off..houses_off + blob_end];
        let houses = parse_house_blob(blob, lat_e6, lon_e6)?;
        streets.push(ParsedStreet {
            norm,
            display,
            postcode,
            reserved1: data[o + 17],
            reserved2: read_u16(data, o + 18),
            lat_e6,
            lon_e6,
            houses,
        });
    }
    if expected_house_off != houses_len {
        return Err(FormatError::new(
            "SMGC house blobs do not cover houses section",
        ));
    }

    let mut aliases = Vec::with_capacity(alias_count);
    let mut prev_alias_key: Option<(Vec<u8>, u32)> = None;
    for i in 0..alias_count {
        let o = aliases_off + i * SMGC_ALIAS_SIZE;
        let norm_off = read_u32(data, o);
        let norm_len = read_u16(data, o + 4) as u32;
        let disp_len = read_u16(data, o + 6) as u32;
        let disp_off = read_u32(data, o + 8);
        let place_idx = read_u32(data, o + 12);
        if place_idx as usize >= place_count {
            return Err(FormatError::new("SMGC alias place index out of range"));
        }
        let norm = read_pool_string(
            data,
            strings_off,
            strings_len,
            norm_off,
            norm_len,
            "alias norm",
            &mut pool_offsets,
        )?;
        let display = read_pool_string(
            data,
            strings_off,
            strings_len,
            disp_off,
            disp_len,
            "alias display",
            &mut pool_offsets,
        )?;
        let key = (norm.as_bytes().to_vec(), place_idx);
        if let Some(prev) = &prev_alias_key {
            if key < *prev {
                return Err(FormatError::new("SMGC aliases are not sorted"));
            }
        }
        prev_alias_key = Some(key);
        aliases.push(ParsedAlias {
            norm,
            display,
            place_idx,
            norm_off,
            disp_off,
        });
    }

    // Verify the source pool is exactly the referenced unique strings in
    // contiguous offset order.
    let mut ordered: Vec<(u32, usize)> = pool_offsets
        .iter()
        .filter(|(bytes, _)| !bytes.is_empty())
        .map(|(bytes, &off)| (off, bytes.len()))
        .collect();
    ordered.sort_unstable();
    let mut covered = 0usize;
    for (off, len) in ordered {
        if off as usize != covered {
            return Err(FormatError::new(
                "SMGC string pool has gaps or overlapping strings",
            ));
        }
        covered += len;
    }
    if covered != strings_len as usize {
        return Err(FormatError::new(
            "SMGC string pool is not covered by referenced strings",
        ));
    }

    let mut expected_street_start = 0usize;
    for place in &places {
        if place.street_start as usize != expected_street_start {
            return Err(FormatError::new(
                "SMGC place street ranges are not contiguous",
            ));
        }
        expected_street_start = expected_street_start
            .checked_add(place.street_count as usize)
            .filter(|&v| v <= street_count)
            .ok_or_else(|| FormatError::new("SMGC place street range overflow"))?;
    }
    if expected_street_start != street_count {
        return Err(FormatError::new(
            "SMGC place street ranges do not cover streets",
        ));
    }

    let total_addresses: u64 = places.iter().map(|p| p.address_count as u64).sum();
    if total_addresses != address_count as u64 {
        return Err(FormatError::new(
            "SMGC header address_count does not match place rows",
        ));
    }

    Ok(ParsedSmgc {
        flags,
        reserved,
        strings: data[strings_off..strings_off + strings_len as usize].to_vec(),
        places,
        streets,
        aliases,
    })
}

/// Convert SMGC v1 `geocoder.bin` bytes into a lossless `SCRGEO1` record pack.
pub fn encode_smgc_v1_to_pack(smgc: &[u8]) -> Result<Vec<u8>, FormatError> {
    let parsed = parse_smgc_for_conversion(smgc)?;

    // Validate place order and assign tie ranks + stable keys.
    let mut place_tie_ranks = Vec::with_capacity(parsed.places.len());
    let mut prev_place_key: Option<(Reverse<u32>, Reverse<u32>, String, String)> = None;
    let mut rank = 0u32;
    for place in &parsed.places {
        let key = (
            Reverse(place.population),
            Reverse(place.street_count),
            normalize_name(&place.name),
            place.name.clone(),
        );
        if let Some(prev) = &prev_place_key {
            if key < *prev {
                return Err(FormatError::new("SMGC places are not sorted"));
            }
            if key == *prev {
                rank = rank
                    .checked_add(1)
                    .ok_or_else(|| FormatError::new("SMGC place tie rank overflow"))?;
            } else {
                rank = 0;
            }
        }
        place_tie_ranks.push(rank);
        prev_place_key = Some(key);
    }

    let mut used_keys = HashSet::new();
    let mut place_keys = Vec::with_capacity(parsed.places.len());
    for place in &parsed.places {
        let base = place_key_base(&place.name, place.admin_level, place.lat_e6, place.lon_e6);
        place_keys.push(alloc_unique_key(base, &mut used_keys));
    }

    let place_id_map = assign_stable_ids(place_keys.iter().copied(), b"geo-place-id");
    // Build street rows + validate per-place sort order.
    let mut street_rows: Vec<(u64, StreetRow)> = Vec::with_capacity(parsed.streets.len());
    let mut street_cursor = 0usize;
    for (place_idx, place) in parsed.places.iter().enumerate() {
        let place_key = place_keys[place_idx];
        let end = street_cursor + place.street_count as usize;
        let mut prev_sort: Option<(&[u8], &[u8], &[u8])> = None;
        let mut street_rank = 0u32;
        for street in &parsed.streets[street_cursor..end] {
            let sort_key = (
                street.norm.as_bytes(),
                street.postcode.as_bytes(),
                street.display.as_bytes(),
            );
            if let Some(prev) = prev_sort {
                if sort_key < prev {
                    return Err(FormatError::new("SMGC streets are not sorted within place"));
                }
                if sort_key == prev {
                    street_rank = street_rank
                        .checked_add(1)
                        .ok_or_else(|| FormatError::new("SMGC street tie rank overflow"))?;
                } else {
                    street_rank = 0;
                }
            }
            prev_sort = Some(sort_key);
            let base = stable_key(
                b"geo-street",
                &[
                    &place_key.to_le_bytes(),
                    street.norm.as_bytes(),
                    street.postcode.as_bytes(),
                ],
            );
            let key = alloc_unique_key(base, &mut used_keys);
            street_rows.push((
                key,
                StreetRow {
                    place_id: place_id_map[&place_key],
                    norm: street.norm.clone(),
                    display: street.display.clone(),
                    postcode: street.postcode.clone(),
                    reserved1: street.reserved1,
                    reserved2: street.reserved2,
                    lat_e6: street.lat_e6,
                    lon_e6: street.lon_e6,
                    tie_rank: street_rank,
                },
            ));
        }
        street_cursor = end;
    }
    let street_ref_map =
        assign_stable_ids(street_rows.iter().map(|(key, _)| *key), b"geo-street-id");
    let mut used_house_keys: HashSet<u64> = HashSet::new();
    let mut house_records: Vec<GeocoderRecord> = Vec::new();
    for (street, (street_key, _)) in parsed.streets.iter().zip(street_rows.iter()) {
        let street_ref = street_ref_map[street_key];
        for house in &street.houses {
            let base = stable_key(
                b"geo-house",
                &[&street_key.to_le_bytes(), house.hn.as_bytes()],
            );
            let key = alloc_unique_key(base, &mut used_house_keys);
            house_records.push(GeocoderRecord::new(
                GeocoderRecordKind::House,
                key,
                encode_house_row(&HouseRow {
                    street_ref,
                    housenumber: house.hn.clone(),
                    coord: house.coord.clone(),
                })?,
            ));
        }
    }

    // Build alias metadata in source order and group indices per place.
    struct AliasMeta {
        key: u64,
        row: AliasRow,
        norm_off: u32,
        disp_off: u32,
    }
    let mut alias_meta: Vec<AliasMeta> = Vec::with_capacity(parsed.aliases.len());
    let mut aliases_by_place: Vec<Vec<usize>> =
        (0..parsed.places.len()).map(|_| Vec::new()).collect();
    for (source_idx, alias) in parsed.aliases.iter().enumerate() {
        let place_key = place_keys[alias.place_idx as usize];
        let base = stable_key(
            b"geo-alias",
            &[&place_key.to_le_bytes(), alias.norm.as_bytes()],
        );
        let key = alloc_unique_key(base, &mut used_keys);
        aliases_by_place[alias.place_idx as usize].push(source_idx);
        alias_meta.push(AliasMeta {
            key,
            row: AliasRow {
                place_key,
                norm: alias.norm.clone(),
                display: alias.display.clone(),
            },
            norm_off: alias.norm_off,
            disp_off: alias.disp_off,
        });
    }

    // Recover per-place alias insertion order from string-pool offsets.
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let mut ordered_alias_indices: Vec<Vec<usize>> =
        (0..parsed.places.len()).map(|_| Vec::new()).collect();
    let mut place_alias_keys: Vec<Vec<u64>> =
        (0..parsed.places.len()).map(|_| Vec::new()).collect();
    let mut street_starts: Vec<usize> = Vec::with_capacity(parsed.places.len());
    let mut cursor = 0usize;
    for place in &parsed.places {
        street_starts.push(cursor);
        cursor += place.street_count as usize;
    }
    for (place_idx, place) in parsed.places.iter().enumerate() {
        seen.insert(place.name.as_bytes().to_vec());
        let start = street_starts[place_idx];
        let end = start + place.street_count as usize;
        for street in &parsed.streets[start..end] {
            seen.insert(street.norm.as_bytes().to_vec());
            seen.insert(street.display.as_bytes().to_vec());
            seen.insert(street.postcode.as_bytes().to_vec());
        }
        let mut with_new: Vec<(u32, usize, usize)> = Vec::new();
        let mut no_new: Vec<(usize, usize)> = Vec::new();
        for (local, &alias_idx) in aliases_by_place[place_idx].iter().enumerate() {
            let meta = &alias_meta[alias_idx];
            let norm_bytes = meta.row.norm.as_bytes();
            let display_bytes = meta.row.display.as_bytes();
            let mut new_offsets: Vec<u32> = Vec::new();
            if !seen.contains(norm_bytes) {
                new_offsets.push(meta.norm_off);
            }
            if display_bytes != norm_bytes && !seen.contains(display_bytes) {
                new_offsets.push(meta.disp_off);
            }
            if let Some(&min_off) = new_offsets.iter().min() {
                with_new.push((min_off, alias_idx, local));
            } else {
                no_new.push((alias_idx, local));
            }
        }
        with_new.sort_unstable();
        no_new.sort_unstable();
        let mut ordered: Vec<usize> = with_new.iter().map(|x| x.2).collect();
        ordered.extend(no_new.iter().map(|x| x.1));
        let mut keys = Vec::with_capacity(aliases_by_place[place_idx].len());
        for local in ordered {
            let alias_idx = aliases_by_place[place_idx][local];
            keys.push(alias_meta[alias_idx].key);
            ordered_alias_indices[place_idx].push(alias_idx);
        }
        place_alias_keys[place_idx] = keys;
        for &alias_idx in &ordered_alias_indices[place_idx] {
            let row = &alias_meta[alias_idx].row;
            seen.insert(row.norm.as_bytes().to_vec());
            seen.insert(row.display.as_bytes().to_vec());
        }
    }

    // Simulate SMGC string-pool interning in materialized order and check it
    // reproduces the source pool exactly.
    let mut pool = StringPool::new();
    for (place_idx, place) in parsed.places.iter().enumerate() {
        pool.intern(&place.name, 65535)?;
        let start = street_starts[place_idx];
        let end = start + place.street_count as usize;
        for street in &parsed.streets[start..end] {
            pool.intern(&street.norm, 65535)?;
            pool.intern(&street.display, 65535)?;
            pool.intern(&street.postcode, 255)?;
        }
        for &alias_idx in &ordered_alias_indices[place_idx] {
            let row = &alias_meta[alias_idx].row;
            pool.intern(&row.norm, 65535)?;
            pool.intern(&row.display, 65535)?;
        }
    }
    if pool.buf != parsed.strings {
        return Err(FormatError::new(
            "SMGC string pool cannot be reproduced from record order",
        ));
    }

    let mut records = Vec::with_capacity(
        parsed.places.len() + alias_meta.len() + street_rows.len() + house_records.len(),
    );
    for (place_idx, place) in parsed.places.iter().enumerate() {
        let row = PlaceRow {
            name: place.name.clone(),
            admin_level: place.admin_level,
            flags: place.flags,
            population: place.population,
            address_count: place.address_count,
            lat_e6: place.lat_e6,
            lon_e6: place.lon_e6,
            tie_rank: place_tie_ranks[place_idx],
            alias_keys: place_alias_keys[place_idx].clone(),
        };
        records.push(GeocoderRecord::new(
            GeocoderRecordKind::Place,
            place_keys[place_idx],
            encode_place_row(&row)?,
        ));
    }
    for meta in &alias_meta {
        records.push(GeocoderRecord::new(
            GeocoderRecordKind::Alias,
            meta.key,
            encode_alias_row(&meta.row)?,
        ));
    }
    for (key, row) in &street_rows {
        records.push(GeocoderRecord::new(
            GeocoderRecordKind::Street,
            *key,
            encode_street_row(row)?,
        ));
    }
    records.extend(house_records);

    let config = GeocoderPackConfig {
        smgc_flags: parsed.flags,
        smgc_reserved: parsed.reserved,
    };
    let pack = encode_geocoder_row_pack(&records, &config)?;
    Ok(pack)
}

/// Alias for [`encode_smgc_v1_to_pack`].
pub fn package_geocoder(smgc: &[u8]) -> Result<Vec<u8>, FormatError> {
    encode_smgc_v1_to_pack(smgc)
}

struct GeocoderPackRowIter<'a> {
    data: &'a [u8],
    header: GeocoderPackHeader,
    iter: StreamIndexIter<'a>,
    seen: u64,
    counts: GeocoderRecordCounts,
    finished: bool,
}

impl<'a> GeocoderPackRowIter<'a> {
    fn new(data: &'a [u8]) -> Result<Self, FormatError> {
        let header = parse_geocoder_pack_header(data)?;
        verify_full_layout(data, &header)?;
        let index_start = header.index_offset as usize;
        let index_end = index_start
            .checked_add(header.index_len as usize)
            .ok_or_else(|| FormatError::new("geocoder pack index extent overflow"))?;
        let index_bytes = data
            .get(index_start..index_end)
            .ok_or_else(|| FormatError::new("geocoder pack index exceeds file"))?;
        if sha256(index_bytes) != header.index_sha256 {
            return Err(FormatError::new("geocoder pack index checksum mismatch"));
        }
        let iter = StreamIndexIter::new(
            index_bytes,
            GEOCODER_INDEX_MAGIC,
            GEOCODER_INDEX_VERSION,
            &[1, 2, 3, 4],
            header.rows_len,
        )?;
        Ok(Self {
            data,
            header,
            iter,
            seen: 0,
            counts: GeocoderRecordCounts::default(),
            finished: false,
        })
    }

    fn next(&mut self) -> Result<Option<(GeocoderIndexEntry, &'a [u8])>, FormatError> {
        if self.finished {
            return Ok(None);
        }
        let Some(entry) = self.iter.next()? else {
            self.finished = true;
            if self.counts.place != self.header.place_count
                || self.counts.alias != self.header.alias_count
                || self.counts.street != self.header.street_count
                || self.counts.house != self.header.house_count
            {
                return Err(FormatError::new(
                    "geocoder pack index counts mismatch header",
                ));
            }
            let expected = self.header.place_count
                + self.header.alias_count
                + self.header.street_count
                + self.header.house_count;
            if self.seen != expected {
                return Err(FormatError::new("geocoder pack index entry count mismatch"));
            }
            return Ok(None);
        };
        let kind = GeocoderRecordKind::from_u8(entry.kind)
            .ok_or_else(|| FormatError::new("geocoder index kind out of range"))?;
        let start = self
            .header
            .rows_offset
            .checked_add(entry.offset)
            .ok_or_else(|| FormatError::new("geocoder row offset overflow"))?;
        let end = start
            .checked_add(entry.len as u64)
            .ok_or_else(|| FormatError::new("geocoder row extent overflow"))?;
        let payload = self
            .data
            .get(start as usize..end as usize)
            .ok_or_else(|| FormatError::new("geocoder row exceeds rows section"))?;
        match kind {
            GeocoderRecordKind::Place => self.counts.place += 1,
            GeocoderRecordKind::Alias => self.counts.alias += 1,
            GeocoderRecordKind::Street => self.counts.street += 1,
            GeocoderRecordKind::House => self.counts.house += 1,
        }
        self.seen += 1;
        Ok(Some((
            GeocoderIndexEntry {
                kind,
                key: entry.key,
                content_hash: entry.content_hash,
                offset: entry.offset,
                len: entry.len,
            },
            payload,
        )))
    }
}

enum GeocoderPutPayload<'a> {
    Borrowed(&'a [u8]),
    Owned(Vec<u8>),
}

impl<'a> GeocoderPutPayload<'a> {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Borrowed(bytes) => bytes,
            Self::Owned(bytes) => bytes,
        }
    }
}

enum GeocoderPutSource<'a> {
    Row(&'a GeocoderRowPatch),
    Plain(&'a GeocoderRecord),
}

impl<'a> GeocoderPutSource<'a> {
    fn key(&self) -> (u8, u64) {
        match self {
            Self::Row(row) => (row.kind.as_u8(), row.key),
            Self::Plain(row) => (row.kind.as_u8(), row.key),
        }
    }

    fn kind_key(&self) -> (GeocoderRecordKind, u64) {
        match self {
            Self::Row(row) => (row.kind, row.key),
            Self::Plain(row) => (row.kind, row.key),
        }
    }

    fn payload<'b>(&'b self, old: Option<&[u8]>) -> Result<GeocoderPutPayload<'b>, FormatError> {
        match self {
            Self::Row(row) => {
                let new_len = row.new_len as usize;
                if new_len == 0 || new_len > MAX_ROW_LEN {
                    return Err(FormatError::new(
                        "geocoder patch row payload length out of range",
                    ));
                }
                match row.mode {
                    GEOCODER_ROW_MODE_RAW => {
                        if row.data.len() != new_len {
                            return Err(FormatError::new("geocoder raw row length mismatch"));
                        }
                        Ok(GeocoderPutPayload::Borrowed(&row.data))
                    }
                    GEOCODER_ROW_MODE_XOR => {
                        let old = old
                            .ok_or_else(|| FormatError::new("geocoder XOR row requires old row"))?;
                        if row.data.len() != new_len {
                            return Err(FormatError::new("geocoder XOR row delta length mismatch"));
                        }
                        let mut out = Vec::with_capacity(new_len);
                        for (i, byte) in row.data.iter().enumerate().take(new_len) {
                            out.push(*byte ^ old.get(i).copied().unwrap_or(0));
                        }
                        Ok(GeocoderPutPayload::Owned(out))
                    }
                    _ => Err(FormatError::new("geocoder row mode unsupported")),
                }
            }
            Self::Plain(row) => {
                if row.payload.is_empty() || row.payload.len() > MAX_ROW_LEN {
                    return Err(FormatError::new("geocoder row payload length out of range"));
                }
                Ok(GeocoderPutPayload::Borrowed(&row.payload))
            }
        }
    }
}

struct GeocoderTargetWriter {
    rows: BufWriter<File>,
    idx: IndexFileWriter,
    rows_len: u64,
    root_hasher: Sha256,
    counts: GeocoderRecordCounts,
}

impl GeocoderTargetWriter {
    fn emit(
        &mut self,
        kind: GeocoderRecordKind,
        key: u64,
        payload: &[u8],
    ) -> Result<(), FormatError> {
        if payload.is_empty() || payload.len() > MAX_ROW_LEN {
            return Err(FormatError::new("geocoder row length out of range"));
        }
        let len = u32::try_from(payload.len())
            .map_err(|_| FormatError::new("geocoder row length too long"))?;
        let offset = self.rows_len;
        let content_hash = row_content_hash(payload);
        self.idx
            .push(kind.as_u8(), key, content_hash, offset, len)?;
        self.rows.write_all(payload)?;
        self.rows_len = self
            .rows_len
            .checked_add(u64::from(len))
            .ok_or_else(|| FormatError::new("geocoder pack rows extent overflow"))?;
        self.root_hasher.update([kind.as_u8()]);
        self.root_hasher.update(key.to_le_bytes());
        self.root_hasher.update(len.to_le_bytes());
        self.root_hasher.update(payload);
        match kind {
            GeocoderRecordKind::Place => self.counts.place += 1,
            GeocoderRecordKind::Alias => self.counts.alias += 1,
            GeocoderRecordKind::Street => self.counts.street += 1,
            GeocoderRecordKind::House => self.counts.house += 1,
        }
        Ok(())
    }
}

fn geocoder_temp_companion(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn check_geocoder_row_payload(payload: &[u8]) -> Result<(), FormatError> {
    if payload.is_empty() || payload.len() > MAX_ROW_LEN {
        return Err(FormatError::new("geocoder row length out of range"));
    }
    Ok(())
}

fn for_each_geocoder_target_row(
    base_pack: &[u8],
    deletes: &[(GeocoderRecordKind, u64)],
    puts: &[GeocoderPutSource<'_>],
    mut emit: impl FnMut(GeocoderRecordKind, u64, u64, &[u8]) -> Result<(), FormatError>,
    mut on_progress: impl FnMut(u64, u64),
) -> Result<GeocoderPackHeader, FormatError> {
    let mut base_iter = GeocoderPackRowIter::new(base_pack)?;
    let header = base_iter.header.clone();
    let base_total =
        header.place_count + header.alias_count + header.street_count + header.house_count;
    let mut base_pending = base_iter.next()?;
    let mut put_idx = 0usize;
    let mut del_idx = 0usize;
    let put_key = |i: usize| puts.get(i).map(|p| p.key());
    let del_key = |i: usize| deletes.get(i).map(|(kind, key)| (kind.as_u8(), *key));
    loop {
        if let (Some(pk), Some(dk)) = (put_key(put_idx), del_key(del_idx)) {
            if pk == dk {
                return Err(FormatError::new("geocoder row key is both put and deleted"));
            }
        }
        let base_key = base_pending
            .as_ref()
            .map(|(entry, _)| (entry.kind.as_u8(), entry.key));
        match base_key {
            Some(bk) => {
                let dk = del_key(del_idx);
                let pk = put_key(put_idx);
                if let Some(dk) = dk {
                    if dk < bk {
                        return Err(FormatError::new(format!(
                            "patch deletes missing geocoder row kind={} key={}",
                            dk.0, dk.1
                        )));
                    }
                }
                if pk.is_some_and(|pk| pk < bk) {
                    let source = &puts[put_idx];
                    let payload = source.payload(None)?;
                    let (kind, key) = source.kind_key();
                    check_geocoder_row_payload(payload.as_slice())?;
                    emit(
                        kind,
                        key,
                        row_content_hash(payload.as_slice()),
                        payload.as_slice(),
                    )?;
                    put_idx += 1;
                } else {
                    let (entry, payload) = base_pending.take().unwrap();
                    let next_base = base_iter.next()?;
                    let deleted = dk == Some(bk);
                    let replaced = pk == Some(bk);
                    if deleted {
                        if replaced {
                            return Err(FormatError::new(
                                "geocoder row key is both put and deleted",
                            ));
                        }
                        del_idx += 1;
                    } else if replaced {
                        let source = &puts[put_idx];
                        let new_payload = source.payload(Some(payload))?;
                        let (kind, key) = source.kind_key();
                        check_geocoder_row_payload(new_payload.as_slice())?;
                        emit(
                            kind,
                            key,
                            row_content_hash(new_payload.as_slice()),
                            new_payload.as_slice(),
                        )?;
                        put_idx += 1;
                    } else {
                        check_geocoder_row_payload(payload)?;
                        emit(entry.kind, entry.key, entry.content_hash, payload)?;
                    }
                    base_pending = next_base;
                }
            }
            None => {
                if del_idx < deletes.len() {
                    let (kind, key) = deletes[del_idx];
                    return Err(FormatError::new(format!(
                        "patch deletes missing geocoder row kind={} key={}",
                        kind.as_u8(),
                        key
                    )));
                }
                if put_idx < puts.len() {
                    let source = &puts[put_idx];
                    let payload = source.payload(None)?;
                    let (kind, key) = source.kind_key();
                    check_geocoder_row_payload(payload.as_slice())?;
                    emit(
                        kind,
                        key,
                        row_content_hash(payload.as_slice()),
                        payload.as_slice(),
                    )?;
                    put_idx += 1;
                } else {
                    break;
                }
            }
        }
        on_progress(base_iter.seen, base_total);
    }
    Ok(header)
}

/// Fast geocoder pack apply: writes the target pack directly in two passes.
/// The target root/counts come from the patch and the final pack SHA-256
/// proves the file byte-for-byte.
#[allow(clippy::too_many_arguments)]
pub fn apply_geocoder_row_ops_to_pack_file_fast(
    base_pack: &[u8],
    deletes: &[(GeocoderRecordKind, u64)],
    row_patches: &[GeocoderRowPatch],
    plain_puts: &[GeocoderRecord],
    target_root: [u8; 32],
    target_counts: &GeocoderRecordCounts,
    out_path: &Path,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<GeocoderPackSummary, FormatError> {
    if !row_patches.is_empty() && !plain_puts.is_empty() {
        return Err(FormatError::new(
            "patch cannot contain both geocoder puts and row patches",
        ));
    }
    for pair in deletes.windows(2) {
        if (pair[0].0.as_u8(), pair[0].1) >= (pair[1].0.as_u8(), pair[1].1) {
            return Err(FormatError::new("geocoder deletes are not sorted"));
        }
    }
    for pair in row_patches.windows(2) {
        if (pair[0].kind.as_u8(), pair[0].key) >= (pair[1].kind.as_u8(), pair[1].key) {
            return Err(FormatError::new("geocoder row patches are not sorted"));
        }
    }
    for pair in plain_puts.windows(2) {
        if (pair[0].kind.as_u8(), pair[0].key) >= (pair[1].kind.as_u8(), pair[1].key) {
            return Err(FormatError::new("geocoder puts are not sorted"));
        }
    }
    let puts: Vec<GeocoderPutSource<'_>> = if !row_patches.is_empty() {
        row_patches.iter().map(GeocoderPutSource::Row).collect()
    } else {
        plain_puts.iter().map(GeocoderPutSource::Plain).collect()
    };
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    {
        let mut out = BufWriter::with_capacity(256 * 1024, File::create(out_path)?);
        out.write_all(&[0u8; GEOCODER_PACK_HEADER_LEN])?;
        out.flush()?;
    }
    let mut rows_len = 0u64;
    let mut counts = GeocoderRecordCounts::default();
    let header = {
        let index_file = OpenOptions::new().write(true).open(out_path)?;
        let mut idx = IndexFileWriter::new_at(
            BufWriter::with_capacity(256 * 1024, index_file),
            GEOCODER_PACK_HEADER_LEN as u64,
            GEOCODER_INDEX_MAGIC,
            GEOCODER_INDEX_VERSION,
            4,
        )?;
        let header = for_each_geocoder_target_row(
            base_pack,
            deletes,
            &puts,
            |kind, key, content_hash, payload| {
                let len = u32::try_from(payload.len())
                    .map_err(|_| FormatError::new("geocoder row length too long"))?;
                let offset = rows_len;
                idx.push(kind.as_u8(), key, content_hash, offset, len)?;
                rows_len = rows_len
                    .checked_add(u64::from(len))
                    .ok_or_else(|| FormatError::new("geocoder pack rows extent overflow"))?;
                match kind {
                    GeocoderRecordKind::Place => counts.place += 1,
                    GeocoderRecordKind::Alias => counts.alias += 1,
                    GeocoderRecordKind::Street => counts.street += 1,
                    GeocoderRecordKind::House => counts.house += 1,
                }
                Ok(())
            },
            |_, _| {},
        )?;
        idx.finish()?;
        header
    };
    if counts != *target_counts {
        return Err(FormatError::new(
            "patch target geocoder pack counts mismatch",
        ));
    }
    let index_len = std::fs::metadata(out_path)?
        .len()
        .checked_sub(GEOCODER_PACK_HEADER_LEN as u64)
        .ok_or_else(|| FormatError::new("geocoder pack length overflow"))?;
    let index_sha256 = {
        let mut file = File::open(out_path)?;
        let mut hasher = Sha256::new();
        update_hasher_from_file(
            &mut file,
            GEOCODER_PACK_HEADER_LEN as u64,
            index_len,
            &mut hasher,
        )?;
        let digest: [u8; 32] = hasher.finalize().into();
        digest
    };
    let rows_offset = (GEOCODER_PACK_HEADER_LEN as u64)
        .checked_add(index_len)
        .ok_or_else(|| FormatError::new("geocoder pack index extent overflow"))?;
    let new_header = GeocoderPackHeader {
        place_count: counts.place,
        alias_count: counts.alias,
        street_count: counts.street,
        house_count: counts.house,
        index_offset: GEOCODER_PACK_HEADER_LEN as u64,
        index_len,
        rows_offset,
        rows_len,
        root_hash: target_root,
        index_sha256,
        smgc_flags: header.smgc_flags,
        smgc_reserved: header.smgc_reserved,
    };
    let header_bytes = encode_header(&new_header);
    let mut file = OpenOptions::new().read(true).write(true).open(out_path)?;
    let mut file_hasher = Sha256::new();
    file_hasher.update(&header_bytes);
    update_hasher_from_file(
        &mut file,
        GEOCODER_PACK_HEADER_LEN as u64,
        index_len,
        &mut file_hasher,
    )?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&header_bytes)?;
    file.seek(SeekFrom::Start(rows_offset))?;
    let base_total =
        header.place_count + header.alias_count + header.street_count + header.house_count;
    progress(0, base_total);
    let mut last_reported = 0u64;
    let mut rows = BufWriter::with_capacity(256 * 1024, file);
    let mut written = 0u64;
    for_each_geocoder_target_row(
        base_pack,
        deletes,
        &puts,
        |_kind, _key, _content_hash, payload| {
            rows.write_all(payload)?;
            file_hasher.update(payload);
            written = written
                .checked_add(payload.len() as u64)
                .ok_or_else(|| FormatError::new("geocoder pack rows extent overflow"))?;
            Ok(())
        },
        |seen, base_total| {
            let seen = base_total.min(seen);
            if seen.saturating_sub(last_reported) >= 4096 || seen >= base_total {
                last_reported = seen;
                progress(seen, base_total);
            }
        },
    )?;
    progress(base_total, base_total);
    rows.flush()?;
    drop(rows);
    if written != rows_len {
        return Err(FormatError::new("geocoder pack rows length mismatch"));
    }
    let file_len = (GEOCODER_PACK_HEADER_LEN as u64)
        .checked_add(index_len)
        .and_then(|v| v.checked_add(rows_len))
        .ok_or_else(|| FormatError::new("geocoder pack length overflow"))?;
    let file_sha256: [u8; 32] = file_hasher.finalize().into();
    Ok(GeocoderPackSummary {
        file_len,
        root_hash: target_root,
        file_sha256,
        index_sha256,
        counts,
        smgc_flags: header.smgc_flags,
        smgc_reserved: header.smgc_reserved,
    })
}

fn update_hasher_from_file(
    file: &mut File,
    offset: u64,
    len: u64,
    hasher: &mut Sha256,
) -> Result<(), FormatError> {
    file.seek(SeekFrom::Start(offset))?;
    let mut remaining = len;
    let mut buf = vec![0u8; 256 * 1024];
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        let n = file.read(&mut buf[..want])?;
        if n == 0 {
            return Err(FormatError::new("geocoder pack index truncated"));
        }
        hasher.update(&buf[..n]);
        remaining -= n as u64;
    }
    Ok(())
}

/// Stream-apply sorted geocoder row operations onto a base pack and write the
/// exact target pack to `out_path`.
pub fn apply_geocoder_row_ops_to_pack_file(
    base_pack: &[u8],
    deletes: &[(GeocoderRecordKind, u64)],
    row_patches: &[GeocoderRowPatch],
    plain_puts: &[GeocoderRecord],
    out_path: &Path,
) -> Result<GeocoderPackSummary, FormatError> {
    if !row_patches.is_empty() && !plain_puts.is_empty() {
        return Err(FormatError::new(
            "patch cannot contain both geocoder puts and row patches",
        ));
    }
    for pair in deletes.windows(2) {
        if (pair[0].0.as_u8(), pair[0].1) >= (pair[1].0.as_u8(), pair[1].1) {
            return Err(FormatError::new("geocoder deletes are not sorted"));
        }
    }
    for pair in row_patches.windows(2) {
        if (pair[0].kind.as_u8(), pair[0].key) >= (pair[1].kind.as_u8(), pair[1].key) {
            return Err(FormatError::new("geocoder row patches are not sorted"));
        }
    }
    for pair in plain_puts.windows(2) {
        if (pair[0].kind.as_u8(), pair[0].key) >= (pair[1].kind.as_u8(), pair[1].key) {
            return Err(FormatError::new("geocoder puts are not sorted"));
        }
    }
    let puts: Vec<GeocoderPutSource<'_>> = if !row_patches.is_empty() {
        row_patches.iter().map(GeocoderPutSource::Row).collect()
    } else {
        plain_puts.iter().map(GeocoderPutSource::Plain).collect()
    };
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let rows_tmp = geocoder_temp_companion(out_path, ".rows.tmp");
    let idx_tmp = geocoder_temp_companion(out_path, ".idx.tmp");
    let result = (|| -> Result<GeocoderPackSummary, FormatError> {
        let mut base_iter = GeocoderPackRowIter::new(base_pack)?;
        let header = base_iter.header.clone();
        let rows_file = File::create(&rows_tmp)?;
        let idx_file = File::create(&idx_tmp)?;
        let mut writer = GeocoderTargetWriter {
            rows: BufWriter::with_capacity(256 * 1024, rows_file),
            idx: IndexFileWriter::new(
                BufWriter::with_capacity(256 * 1024, idx_file),
                GEOCODER_INDEX_MAGIC,
                GEOCODER_INDEX_VERSION,
                4,
            )?,
            rows_len: 0,
            root_hasher: Sha256::new(),
            counts: GeocoderRecordCounts::default(),
        };
        let mut old_root_hasher = Sha256::new();
        let mut old_counts = GeocoderRecordCounts::default();
        let mut base_pending = base_iter.next()?;
        let mut put_idx = 0usize;
        let mut del_idx = 0usize;
        let put_key = |i: usize| puts.get(i).map(|p| p.key());
        let del_key = |i: usize| deletes.get(i).map(|(kind, key)| (kind.as_u8(), *key));
        loop {
            if let (Some(pk), Some(dk)) = (put_key(put_idx), del_key(del_idx)) {
                if pk == dk {
                    return Err(FormatError::new("geocoder row key is both put and deleted"));
                }
            }
            let base_key = base_pending
                .as_ref()
                .map(|(entry, _)| (entry.kind.as_u8(), entry.key));
            match base_key {
                Some(bk) => {
                    let dk = del_key(del_idx);
                    let pk = put_key(put_idx);
                    if let Some(dk) = dk {
                        if dk < bk {
                            return Err(FormatError::new(format!(
                                "patch deletes missing geocoder row kind={} key={}",
                                dk.0, dk.1
                            )));
                        }
                    }
                    if pk.is_some_and(|pk| pk < bk) {
                        let source = &puts[put_idx];
                        let payload = source.payload(None)?;
                        let (kind, key) = source.kind_key();
                        writer.emit(kind, key, payload.as_slice())?;
                        put_idx += 1;
                    } else {
                        let (entry, payload) = base_pending.take().unwrap();
                        if row_content_hash(payload) != entry.content_hash {
                            return Err(FormatError::new("geocoder row content hash mismatch"));
                        }
                        let len = u32::try_from(payload.len())
                            .map_err(|_| FormatError::new("geocoder row too long"))?;
                        old_root_hasher.update([entry.kind.as_u8()]);
                        old_root_hasher.update(entry.key.to_le_bytes());
                        old_root_hasher.update(len.to_le_bytes());
                        old_root_hasher.update(payload);
                        match entry.kind {
                            GeocoderRecordKind::Place => old_counts.place += 1,
                            GeocoderRecordKind::Alias => old_counts.alias += 1,
                            GeocoderRecordKind::Street => old_counts.street += 1,
                            GeocoderRecordKind::House => old_counts.house += 1,
                        }
                        let next_base = base_iter.next()?;
                        let deleted = dk == Some(bk);
                        let replaced = pk == Some(bk);
                        if deleted {
                            if replaced {
                                return Err(FormatError::new(
                                    "geocoder row key is both put and deleted",
                                ));
                            }
                            del_idx += 1;
                        } else if replaced {
                            let source = &puts[put_idx];
                            let new_payload = source.payload(Some(payload))?;
                            let (kind, key) = source.kind_key();
                            writer.emit(kind, key, new_payload.as_slice())?;
                            put_idx += 1;
                        } else {
                            writer.emit(entry.kind, entry.key, payload)?;
                        }
                        base_pending = next_base;
                    }
                }
                None => {
                    if del_idx < deletes.len() {
                        let (kind, key) = deletes[del_idx];
                        return Err(FormatError::new(format!(
                            "patch deletes missing geocoder row kind={} key={}",
                            kind.as_u8(),
                            key
                        )));
                    }
                    if put_idx < puts.len() {
                        let source = &puts[put_idx];
                        let payload = source.payload(None)?;
                        let (kind, key) = source.kind_key();
                        writer.emit(kind, key, payload.as_slice())?;
                        put_idx += 1;
                    } else {
                        break;
                    }
                }
            }
        }
        let old_root: [u8; 32] = old_root_hasher.finalize().into();
        if old_root != header.root_hash {
            return Err(FormatError::new("geocoder pack root hash mismatch"));
        }
        if old_counts.place != header.place_count
            || old_counts.alias != header.alias_count
            || old_counts.street != header.street_count
            || old_counts.house != header.house_count
        {
            return Err(FormatError::new("geocoder pack decoded counts mismatch"));
        }
        let root_hash: [u8; 32] = writer.root_hasher.finalize().into();
        let counts = writer.counts;
        let rows_len = writer.rows_len;
        let GeocoderTargetWriter { mut rows, idx, .. } = writer;
        rows.flush()?;
        drop(rows);
        idx.finish()?;
        let index_len = std::fs::metadata(&idx_tmp)?.len();
        let index_sha256 = sha256_file(&idx_tmp)?;
        let rows_offset = (GEOCODER_PACK_HEADER_LEN as u64)
            .checked_add(index_len)
            .ok_or_else(|| FormatError::new("geocoder pack index extent overflow"))?;
        let new_header = GeocoderPackHeader {
            place_count: counts.place,
            alias_count: counts.alias,
            street_count: counts.street,
            house_count: counts.house,
            index_offset: GEOCODER_PACK_HEADER_LEN as u64,
            index_len,
            rows_offset,
            rows_len,
            root_hash,
            index_sha256,
            smgc_flags: header.smgc_flags,
            smgc_reserved: header.smgc_reserved,
        };
        let header_bytes = encode_header(&new_header);
        let out_file = File::create(out_path)?;
        let mut out = BufWriter::with_capacity(256 * 1024, out_file);
        let mut file_hasher = Sha256::new();
        out.write_all(&header_bytes)?;
        file_hasher.update(header_bytes);
        let mut copy_buf = vec![0u8; 256 * 1024];
        for tmp in [&idx_tmp, &rows_tmp] {
            let mut file = File::open(tmp)?;
            loop {
                let n = file.read(&mut copy_buf)?;
                if n == 0 {
                    break;
                }
                out.write_all(&copy_buf[..n])?;
                file_hasher.update(&copy_buf[..n]);
            }
        }
        out.flush()?;
        drop(out);
        let file_len = (GEOCODER_PACK_HEADER_LEN as u64)
            .checked_add(index_len)
            .and_then(|v| v.checked_add(rows_len))
            .ok_or_else(|| FormatError::new("geocoder pack length overflow"))?;
        let file_sha256: [u8; 32] = file_hasher.finalize().into();
        Ok(GeocoderPackSummary {
            file_len,
            root_hash,
            file_sha256,
            index_sha256,
            counts,
            smgc_flags: header.smgc_flags,
            smgc_reserved: header.smgc_reserved,
        })
    })();
    let _ = std::fs::remove_file(&rows_tmp);
    let _ = std::fs::remove_file(&idx_tmp);
    result
}

/// Materialize exact SMGC v1 `geocoder.bin` bytes from a `SCRGEO1` pack.
pub fn materialize_smgc_v1(pack: &[u8]) -> Result<Vec<u8>, FormatError> {
    let mut sink = VecSmgcSink::new();
    materialize_smgc_core(pack, &mut sink)?;
    Ok(sink.buf)
}

/// Materialize SMGC v1 bytes directly to `path`, returning the byte length.
pub fn materialize_smgc_v1_to_file(pack: &[u8], path: &Path) -> Result<u64, FormatError> {
    let mut sink = FileSmgcSink::new(path);
    materialize_smgc_core(pack, &mut sink)?;
    Ok(sink.total)
}

/// Materialize SMGC v1 bytes and compare them to `expected` without retaining
/// the output.
pub fn materialize_smgc_v1_matches(pack: &[u8], expected: &[u8]) -> Result<bool, FormatError> {
    let mut sink = CompareSmgcSink::new(expected);
    materialize_smgc_core(pack, &mut sink)?;
    Ok(sink.equal)
}

trait SmgcSink {
    fn begin(&mut self, total_len: usize) -> Result<(), FormatError>;
    fn write_payload(&mut self, data: &[u8]) -> Result<(), FormatError>;
    fn finish(&mut self, header: &[u8; SMGC_HEADER_LEN]) -> Result<(), FormatError>;
}

struct VecSmgcSink {
    buf: Vec<u8>,
    pos: usize,
}

impl VecSmgcSink {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            pos: 0,
        }
    }
}

impl SmgcSink for VecSmgcSink {
    fn begin(&mut self, total_len: usize) -> Result<(), FormatError> {
        let full = total_len
            .checked_add(SMGC_HEADER_LEN)
            .ok_or_else(|| FormatError::new("SMGC total length overflow"))?;
        self.buf.clear();
        self.buf.resize(full, 0);
        self.pos = SMGC_HEADER_LEN;
        Ok(())
    }

    fn write_payload(&mut self, data: &[u8]) -> Result<(), FormatError> {
        let end = self
            .pos
            .checked_add(data.len())
            .ok_or_else(|| FormatError::new("SMGC payload length overflow"))?;
        if end > self.buf.len() {
            return Err(FormatError::new("SMGC payload exceeds total length"));
        }
        self.buf[self.pos..end].copy_from_slice(data);
        self.pos = end;
        Ok(())
    }

    fn finish(&mut self, header: &[u8; SMGC_HEADER_LEN]) -> Result<(), FormatError> {
        if self.pos != self.buf.len() {
            return Err(FormatError::new("SMGC payload length mismatch"));
        }
        self.buf[..SMGC_HEADER_LEN].copy_from_slice(header);
        Ok(())
    }
}

struct FileSmgcSink {
    path: PathBuf,
    file: Option<File>,
    total: u64,
}

impl FileSmgcSink {
    fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            file: None,
            total: 0,
        }
    }
}

impl SmgcSink for FileSmgcSink {
    fn begin(&mut self, total_len: usize) -> Result<(), FormatError> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = File::create(&self.path)?;
        file.write_all(&[0u8; SMGC_HEADER_LEN])?;
        self.file = Some(file);
        self.total = (total_len + SMGC_HEADER_LEN) as u64;
        Ok(())
    }

    fn write_payload(&mut self, data: &[u8]) -> Result<(), FormatError> {
        self.file
            .as_mut()
            .ok_or_else(|| FormatError::new("SMGC sink not started"))?
            .write_all(data)?;
        Ok(())
    }

    fn finish(&mut self, header: &[u8; SMGC_HEADER_LEN]) -> Result<(), FormatError> {
        use std::io::{Seek, SeekFrom};
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| FormatError::new("SMGC sink not started"))?;
        file.flush()?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(header)?;
        file.flush()?;
        Ok(())
    }
}

struct CompareSmgcSink<'a> {
    expected: &'a [u8],
    pos: usize,
    equal: bool,
}

impl<'a> CompareSmgcSink<'a> {
    fn new(expected: &'a [u8]) -> Self {
        Self {
            expected,
            pos: SMGC_HEADER_LEN,
            equal: true,
        }
    }
}

impl SmgcSink for CompareSmgcSink<'_> {
    fn begin(&mut self, total_len: usize) -> Result<(), FormatError> {
        self.pos = SMGC_HEADER_LEN;
        let expected_len = total_len
            .checked_add(SMGC_HEADER_LEN)
            .ok_or_else(|| FormatError::new("SMGC total length overflow"))?;
        if self.expected.len() != expected_len {
            self.equal = false;
        }
        Ok(())
    }

    fn write_payload(&mut self, data: &[u8]) -> Result<(), FormatError> {
        let end = self.pos.saturating_add(data.len());
        if end > self.expected.len() || self.expected[self.pos..end] != *data {
            self.equal = false;
        } else {
            self.pos = end;
            return Ok(());
        }
        // Keep advancing conservatively when the expected length is short.
        self.pos = end.min(self.expected.len());
        Ok(())
    }

    fn finish(&mut self, header: &[u8; SMGC_HEADER_LEN]) -> Result<(), FormatError> {
        if self.expected.len() < SMGC_HEADER_LEN || self.expected[..SMGC_HEADER_LEN] != *header {
            self.equal = false;
        }
        Ok(())
    }
}

struct CompactHouse {
    street_ref: u32,
    lat: i32,
    lon: i32,
    hn_off: u32,
    hn_len: u8,
    absolute: bool,
}

fn house_hn<'a>(hn_buf: &'a [u8], house: &CompactHouse) -> &'a str {
    let start = house.hn_off as usize;
    let end = start + usize::from(house.hn_len);
    // Every entry in hn_buf is validated UTF-8 by parse_compact_house.
    unsafe { std::str::from_utf8_unchecked(&hn_buf[start..end]) }
}

fn parse_compact_house(payload: &[u8], hn_buf: &mut Vec<u8>) -> Result<CompactHouse, FormatError> {
    let mut c = Cursor::new(payload);
    let street_ref = c.u32()?;
    let header = c.u8()?;
    let extended = header & 0x80 != 0;
    let hn_len = (header & 0x7f) as usize;
    if hn_len == 0 {
        return Err(FormatError::new("empty house number"));
    }
    let hn_bytes = c.take(hn_len)?;
    std::str::from_utf8(hn_bytes).map_err(|_| FormatError::new("house number is not UTF-8"))?;
    let hn_off = u32::try_from(hn_buf.len())
        .map_err(|_| FormatError::new("house number offset overflow"))?;
    hn_buf.extend_from_slice(hn_bytes);
    let (lat, lon, absolute) = if extended {
        let mode = c.u8()?;
        match mode {
            0 => (c.i32()?, c.i32()?, false),
            1 => (c.i32()?, c.i32()?, true),
            _ => return Err(FormatError::new("invalid house row coordinate mode")),
        }
    } else {
        let b = c.take(6)?;
        let lat_bits = u32::from(b[0]) | (u32::from(b[1]) << 8) | (u32::from(b[2]) << 16);
        let lon_bits = u32::from(b[3]) | (u32::from(b[4]) << 8) | (u32::from(b[5]) << 16);
        let sign_extend = |v: u32| -> i32 {
            if v & 0x0080_0000 != 0 {
                (v | 0xff00_0000) as i32
            } else {
                v as i32
            }
        };
        (sign_extend(lat_bits), sign_extend(lon_bits), false)
    };
    c.finish()?;
    Ok(CompactHouse {
        street_ref,
        lat,
        lon,
        hn_off,
        hn_len: hn_len as u8,
        absolute,
    })
}

fn encode_street_house_blob_compact(
    hn_buf: &[u8],
    houses: &[CompactHouse],
) -> Result<Vec<u8>, FormatError> {
    if houses.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    put_varint(&mut out, houses.len() as u64);
    for house in houses {
        let hn = house_hn(hn_buf, house).as_bytes();
        if hn.is_empty() || hn.len() > 127 {
            return Err(FormatError::new("house number length out of range"));
        }
        let (lat_e6, lon_e6) = if house.absolute {
            (house.lat, house.lon)
        } else {
            (
                i32::try_from(i64::from(house.lat) * 10)
                    .map_err(|_| FormatError::new("house latitude out of range"))?,
                i32::try_from(i64::from(house.lon) * 10)
                    .map_err(|_| FormatError::new("house longitude out of range"))?,
            )
        };
        out.push(0x80 | hn.len() as u8);
        out.extend_from_slice(hn);
        out.extend_from_slice(&(lat_e6 as u32).to_le_bytes());
        out.extend_from_slice(&(lon_e6 as u32).to_le_bytes());
    }
    Ok(out)
}

fn materialize_smgc_core<S: SmgcSink>(pack: &[u8], sink: &mut S) -> Result<(), FormatError> {
    let parsed = parse_smgc_pack(pack)?;
    materialize_parsed(parsed, sink, true)
}

/// Materialize an already-read pack and discard the pack bytes before building
/// the SMGC output buffers.
pub fn materialize_smgc_v1_matches_owned(
    pack: Vec<u8>,
    expected: &[u8],
) -> Result<bool, FormatError> {
    let parsed = parse_smgc_pack(&pack)?;
    drop(pack);
    let mut sink = CompareSmgcSink::new(expected);
    materialize_parsed(parsed, &mut sink, true)?;
    Ok(sink.equal)
}

/// Read a `SCRGEO1` pack file, release its bytes after parsing, and write the
/// materialized SMGC v1 bytes to `out_path`.
pub fn materialize_smgc_v1_pack_file_to_file(
    pack_path: &Path,
    out_path: &Path,
) -> Result<u64, FormatError> {
    let parsed = parse_smgc_pack_file(pack_path)?;
    let mut sink = FileSmgcSink::new(out_path);
    materialize_parsed(parsed, &mut sink, true)?;
    Ok(sink.total)
}

/// Materialize a `SCRGEO1` pack file without revalidating per-row hashes,
/// counts, or the pack root. Install trusts the container index that already
/// authenticated the chunk; this exists to avoid hashing every row on ARM.
pub fn materialize_smgc_v1_pack_file_to_file_fast(
    pack_path: &Path,
    out_path: &Path,
) -> Result<u64, FormatError> {
    let parsed = parse_smgc_pack_file_mode(pack_path, false)?;
    let mut sink = FileSmgcSink::new(out_path);
    materialize_parsed(parsed, &mut sink, false)?;
    Ok(sink.total)
}

/// Materialize a `SCRGEO1` pack file and compare the bytes to `expected`.
pub fn materialize_smgc_v1_matches_file(
    pack_path: &Path,
    expected: &[u8],
) -> Result<bool, FormatError> {
    let parsed = parse_smgc_pack_file(pack_path)?;
    let mut sink = CompareSmgcSink::new(expected);
    materialize_parsed(parsed, &mut sink, true)?;
    Ok(sink.equal)
}

/// Parse header and layout of a geocoder pack file and compute its summary
/// without loading the pack into memory.
pub fn geocoder_pack_summary_file(path: &Path) -> Result<GeocoderPackSummary, FormatError> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut header_buf = [0u8; GEOCODER_PACK_HEADER_LEN];
    file.read_exact(&mut header_buf)?;
    let header = parse_geocoder_pack_header(&header_buf)?;
    let expected_len = header
        .rows_offset
        .checked_add(header.rows_len)
        .ok_or_else(|| FormatError::new("geocoder pack length overflow"))?;
    if file_len != expected_len {
        return Err(FormatError::new("geocoder pack length mismatch"));
    }
    let file_sha256 = crate::stream::sha256_file(path)?;
    Ok(GeocoderPackSummary {
        file_len,
        root_hash: header.root_hash,
        file_sha256,
        index_sha256: header.index_sha256,
        counts: GeocoderRecordCounts {
            place: header.place_count,
            alias: header.alias_count,
            street: header.street_count,
            house: header.house_count,
        },
        smgc_flags: header.smgc_flags,
        smgc_reserved: header.smgc_reserved,
    })
}

fn parse_smgc_pack_file(path: &Path) -> Result<ParsedSmgcPack, FormatError> {
    parse_smgc_pack_file_mode(path, true)
}

fn parse_smgc_pack_file_mode(path: &Path, verify: bool) -> Result<ParsedSmgcPack, FormatError> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut header_buf = [0u8; GEOCODER_PACK_HEADER_LEN];
    file.read_exact(&mut header_buf)?;
    let header = parse_geocoder_pack_header(&header_buf)?;
    let expected_len = header
        .rows_offset
        .checked_add(header.rows_len)
        .ok_or_else(|| FormatError::new("geocoder pack length overflow"))?;
    if file_len != expected_len {
        return Err(FormatError::new("geocoder pack length mismatch"));
    }
    let index_len = usize::try_from(header.index_len)
        .map_err(|_| FormatError::new("geocoder pack index too large"))?;
    let mut index_bytes = vec![0u8; index_len];
    file.seek(SeekFrom::Start(header.index_offset))?;
    file.read_exact(&mut index_bytes)?;
    if verify && sha256(&index_bytes) != header.index_sha256 {
        return Err(FormatError::new("geocoder pack index checksum mismatch"));
    }
    if verify {
        let mut pre_iter = StreamIndexIter::new(
            &index_bytes,
            GEOCODER_INDEX_MAGIC,
            GEOCODER_INDEX_VERSION,
            &[1, 2, 3, 4],
            header.rows_len,
        )?;
        let mut pre_counts = GeocoderRecordCounts::default();
        while let Some(entry) = pre_iter.next()? {
            match GeocoderRecordKind::from_u8(entry.kind)
                .ok_or_else(|| FormatError::new("geocoder index kind out of range"))?
            {
                GeocoderRecordKind::Place => pre_counts.place += 1,
                GeocoderRecordKind::Alias => pre_counts.alias += 1,
                GeocoderRecordKind::Street => pre_counts.street += 1,
                GeocoderRecordKind::House => pre_counts.house += 1,
            }
        }
        if pre_counts.place != header.place_count
            || pre_counts.alias != header.alias_count
            || pre_counts.street != header.street_count
            || pre_counts.house != header.house_count
        {
            return Err(FormatError::new(
                "geocoder pack index counts mismatch header",
            ));
        }
    }
    let to_cap = |value: u64| -> usize { usize::try_from(value).unwrap_or(usize::MAX / 32) };
    let mut iter = StreamIndexIter::new(
        &index_bytes,
        GEOCODER_INDEX_MAGIC,
        GEOCODER_INDEX_VERSION,
        &[1, 2, 3, 4],
        header.rows_len,
    )?;
    let mut rows_file = File::open(path)?;
    rows_file.seek(SeekFrom::Start(header.rows_offset))?;
    let mut rows = BufReader::with_capacity(256 * 1024, rows_file);
    let mut row_buf = Vec::new();
    let mut places: BTreeMap<u64, PlaceRow> = BTreeMap::new();
    let mut aliases: BTreeMap<u64, AliasRow> = BTreeMap::new();
    let mut raw_streets: Vec<(u64, StreetRow)> = Vec::with_capacity(to_cap(header.street_count));
    let mut houses: Vec<CompactHouse> = Vec::with_capacity(to_cap(header.house_count));
    let mut hn_buf: Vec<u8> = Vec::new();
    let mut root_hasher = Sha256::new();
    let mut counts = GeocoderRecordCounts::default();
    while let Some(entry) = iter.next()? {
        let kind = GeocoderRecordKind::from_u8(entry.kind)
            .ok_or_else(|| FormatError::new("geocoder index kind out of range"))?;
        row_buf.resize(entry.len as usize, 0);
        rows.read_exact(&mut row_buf)?;
        let payload = row_buf.as_slice();
        if verify {
            if row_content_hash(payload) != entry.content_hash {
                return Err(FormatError::new("geocoder row content hash mismatch"));
            }
            root_hasher.update([kind.as_u8()]);
            root_hasher.update(entry.key.to_le_bytes());
            root_hasher.update(entry.len.to_le_bytes());
            root_hasher.update(payload);
        }
        match kind {
            GeocoderRecordKind::Place => {
                counts.place += 1;
                let row = decode_place_row(payload)?;
                places.insert(entry.key, row);
            }
            GeocoderRecordKind::Alias => {
                counts.alias += 1;
                let row = decode_alias_row(payload)?;
                aliases.insert(entry.key, row);
            }
            GeocoderRecordKind::Street => {
                counts.street += 1;
                let row = decode_street_row(payload)?;
                raw_streets.push((entry.key, row));
            }
            GeocoderRecordKind::House => {
                counts.house += 1;
                let row = parse_compact_house(payload, &mut hn_buf)?;
                houses.push(row);
            }
        }
    }
    if verify {
        let root: [u8; 32] = root_hasher.finalize().into();
        if root != header.root_hash {
            return Err(FormatError::new("geocoder pack root hash mismatch"));
        }
        if counts.place != header.place_count
            || counts.alias != header.alias_count
            || counts.street != header.street_count
            || counts.house != header.house_count
        {
            return Err(FormatError::new("geocoder pack decoded counts mismatch"));
        }
        if places.len() as u64 != header.place_count
            || aliases.len() as u64 != header.alias_count
            || houses.len() as u64 != header.house_count
        {
            return Err(FormatError::new("geocoder pack row counts mismatch"));
        }
    }
    Ok(ParsedSmgcPack {
        header,
        places,
        aliases,
        raw_streets,
        houses,
        hn_buf,
    })
}

struct ParsedSmgcPack {
    header: GeocoderPackHeader,
    places: BTreeMap<u64, PlaceRow>,
    aliases: BTreeMap<u64, AliasRow>,
    raw_streets: Vec<(u64, StreetRow)>,
    houses: Vec<CompactHouse>,
    hn_buf: Vec<u8>,
}

fn parse_smgc_pack(pack: &[u8]) -> Result<ParsedSmgcPack, FormatError> {
    let mut pre_counts = GeocoderRecordCounts::default();
    let mut pre_iter = GeocoderPackRowIter::new(pack)?;
    while let Some((entry, _)) = pre_iter.next()? {
        match entry.kind {
            GeocoderRecordKind::Place => pre_counts.place += 1,
            GeocoderRecordKind::Alias => pre_counts.alias += 1,
            GeocoderRecordKind::Street => pre_counts.street += 1,
            GeocoderRecordKind::House => pre_counts.house += 1,
        }
    }
    let to_cap = |value: u64| -> usize { usize::try_from(value).unwrap_or(usize::MAX / 32) };
    let mut iter = GeocoderPackRowIter::new(pack)?;
    let header = iter.header.clone();
    let mut places: BTreeMap<u64, PlaceRow> = BTreeMap::new();
    let mut aliases: BTreeMap<u64, AliasRow> = BTreeMap::new();
    let mut raw_streets: Vec<(u64, StreetRow)> = Vec::with_capacity(to_cap(pre_counts.street));
    let mut houses: Vec<CompactHouse> = Vec::with_capacity(to_cap(pre_counts.house));
    let mut hn_buf: Vec<u8> = Vec::new();
    let mut root_hasher = Sha256::new();
    let mut counts = GeocoderRecordCounts::default();
    while let Some((entry, payload)) = iter.next()? {
        if row_content_hash(payload) != entry.content_hash {
            return Err(FormatError::new("geocoder row content hash mismatch"));
        }
        let len =
            u32::try_from(payload.len()).map_err(|_| FormatError::new("geocoder row too long"))?;
        root_hasher.update([entry.kind.as_u8()]);
        root_hasher.update(entry.key.to_le_bytes());
        root_hasher.update(len.to_le_bytes());
        root_hasher.update(payload);
        match entry.kind {
            GeocoderRecordKind::Place => {
                counts.place += 1;
                let row = decode_place_row(payload)?;
                places.insert(entry.key, row);
            }
            GeocoderRecordKind::Alias => {
                counts.alias += 1;
                let row = decode_alias_row(payload)?;
                aliases.insert(entry.key, row);
            }
            GeocoderRecordKind::Street => {
                counts.street += 1;
                let row = decode_street_row(payload)?;
                raw_streets.push((entry.key, row));
            }
            GeocoderRecordKind::House => {
                counts.house += 1;
                let row = parse_compact_house(payload, &mut hn_buf)?;
                houses.push(row);
            }
        }
    }
    let root: [u8; 32] = root_hasher.finalize().into();
    if root != header.root_hash {
        return Err(FormatError::new("geocoder pack root hash mismatch"));
    }
    if counts.place != header.place_count
        || counts.alias != header.alias_count
        || counts.street != header.street_count
        || counts.house != header.house_count
    {
        return Err(FormatError::new("geocoder pack decoded counts mismatch"));
    }
    if places.len() as u64 != header.place_count
        || aliases.len() as u64 != header.alias_count
        || houses.len() as u64 != header.house_count
    {
        return Err(FormatError::new("geocoder pack row counts mismatch"));
    }
    Ok(ParsedSmgcPack {
        header,
        places,
        aliases,
        raw_streets,
        houses,
        hn_buf,
    })
}

fn materialize_parsed<S: SmgcSink>(
    parsed: ParsedSmgcPack,
    sink: &mut S,
    verify: bool,
) -> Result<(), FormatError> {
    let ParsedSmgcPack {
        header,
        places,
        aliases,
        raw_streets,
        mut houses,
        hn_buf,
    } = parsed;

    let street_total = raw_streets.len() as u64;
    let place_id_map = assign_stable_ids(places.keys().copied(), b"geo-place-id");
    let id_to_place: HashMap<u32, u64> = place_id_map
        .iter()
        .map(|(place_key, id)| (*id, *place_key))
        .collect();
    let mut streets_by_place: HashMap<u64, Vec<(u64, StreetRow)>> = HashMap::new();
    for (street_key, street) in raw_streets {
        let place_key = id_to_place
            .get(&street.place_id)
            .copied()
            .ok_or_else(|| FormatError::new("street references unknown place id"))?;
        streets_by_place
            .entry(place_key)
            .or_default()
            .push((street_key, street));
    }
    if verify {
        if street_total != header.street_count {
            return Err(FormatError::new("geocoder pack street row count mismatch"));
        }
        for street_key in streets_by_place.keys() {
            if !places.contains_key(street_key) {
                return Err(FormatError::new("street references unknown place key"));
            }
        }
        for alias in aliases.values() {
            if !places.contains_key(&alias.place_key) {
                return Err(FormatError::new("alias references unknown place key"));
            }
        }
        let mut referenced_aliases: HashSet<u64> = HashSet::new();
        for (place_key, place) in &places {
            for alias_key in &place.alias_keys {
                if !referenced_aliases.insert(*alias_key) {
                    return Err(FormatError::new("place references duplicate alias key"));
                }
                let alias = aliases
                    .get(alias_key)
                    .ok_or_else(|| FormatError::new("place references missing alias key"))?;
                if alias.place_key != *place_key {
                    return Err(FormatError::new("place alias key belongs to another place"));
                }
            }
        }
        if referenced_aliases.len() != aliases.len() {
            return Err(FormatError::new(
                "geocoder alias row is not referenced by its place",
            ));
        }
    }

    let mut place_order: Vec<u64> = places.keys().copied().collect();
    let mut street_counts: HashMap<u64, u32> = HashMap::new();
    for (place_key, streets) in &streets_by_place {
        street_counts.insert(
            *place_key,
            u32::try_from(streets.len())
                .map_err(|_| FormatError::new("too many streets in place"))?,
        );
    }
    place_order.sort_by(|a, b| {
        let pa = &places[a];
        let pb = &places[b];
        pb.population
            .cmp(&pa.population)
            .then_with(|| {
                let sa = street_counts.get(a).copied().unwrap_or(0);
                let sb = street_counts.get(b).copied().unwrap_or(0);
                sb.cmp(&sa)
            })
            .then_with(|| cmp_lowercase(&normalize_name(&pa.name), &normalize_name(&pb.name)))
            .then_with(|| pa.name.cmp(&pb.name))
            .then_with(|| pa.tie_rank.cmp(&pb.tie_rank))
            .then_with(|| a.cmp(b))
    });

    let street_ref_map = assign_stable_ids(
        streets_by_place
            .values()
            .flat_map(|streets| streets.iter().map(|(key, _)| *key)),
        b"geo-street-id",
    );
    if verify {
        let ref_to_street: HashMap<u32, u64> = street_ref_map
            .iter()
            .map(|(street_key, street_ref)| (*street_ref, *street_key))
            .collect();
        for house in &houses {
            if !ref_to_street.contains_key(&house.street_ref) {
                return Err(FormatError::new(
                    "house row references unknown street reference",
                ));
            }
        }
    }

    for streets in streets_by_place.values_mut() {
        streets.sort_by(|(ka, a), (kb, b)| {
            a.norm
                .as_bytes()
                .cmp(b.norm.as_bytes())
                .then_with(|| a.postcode.as_bytes().cmp(b.postcode.as_bytes()))
                .then_with(|| a.display.as_bytes().cmp(b.display.as_bytes()))
                .then_with(|| a.tie_rank.cmp(&b.tie_rank))
                .then_with(|| ka.cmp(kb))
        });
    }

    houses.sort_unstable_by_key(|house| house.street_ref);
    let mut group_start = 0usize;
    while group_start < houses.len() {
        let street_ref = houses[group_start].street_ref;
        let mut group_end = group_start + 1;
        while group_end < houses.len() && houses[group_end].street_ref == street_ref {
            group_end += 1;
        }
        houses[group_start..group_end]
            .sort_unstable_by(|a, b| natural_hn_cmp(house_hn(&hn_buf, a), house_hn(&hn_buf, b)));
        group_start = group_end;
    }
    if verify {
        for pair in houses.windows(2) {
            if pair[0].street_ref == pair[1].street_ref
                && house_hn(&hn_buf, &pair[0]) == house_hn(&hn_buf, &pair[1])
            {
                return Err(FormatError::new("duplicate house number in street"));
            }
        }
    }
    let mut house_ranges: HashMap<u32, (usize, usize)> = HashMap::new();
    let mut pos = 0usize;
    while pos < houses.len() {
        let street_ref = houses[pos].street_ref;
        let start = pos;
        pos += 1;
        while pos < houses.len() && houses[pos].street_ref == street_ref {
            pos += 1;
        }
        house_ranges.insert(street_ref, (start, pos));
    }

    let mut pool = StringPool::new();
    let mut places_buf = Vec::new();
    let mut aliases_buf_entries: Vec<(Vec<u8>, u32, u32, u32, u32, u32)> = Vec::new();
    let mut streets_buf = Vec::new();
    let mut houses_buf = Vec::new();
    let mut total_streets: u32 = 0;
    let mut total_addresses: u64 = 0;

    for (place_index, place_key) in place_order.iter().enumerate() {
        let place = &places[place_key];
        let (name_off, name_len) = pool.intern(&place.name, 65535)?;
        let name_len = u16::try_from(name_len)
            .map_err(|_| FormatError::new("place name exceeds SMGC u16 length"))?;
        let street_start = total_streets;
        if let Some(streets) = streets_by_place.get(place_key) {
            for (street_key, street) in streets {
                let (norm_off, norm_len) = pool.intern(&street.norm, 65535)?;
                let (disp_off, disp_len) = pool.intern(&street.display, 65535)?;
                let (pc_off, pc_len) = pool.intern(&street.postcode, 255)?;
                let norm_len = u16::try_from(norm_len)
                    .map_err(|_| FormatError::new("street norm exceeds SMGC u16 length"))?;
                let disp_len = u16::try_from(disp_len)
                    .map_err(|_| FormatError::new("street display exceeds SMGC u16 length"))?;
                let pc_len = u8::try_from(pc_len)
                    .map_err(|_| FormatError::new("street postcode exceeds SMGC u8 length"))?;
                let street_ref = street_ref_map[street_key];
                let street_houses = house_ranges
                    .get(&street_ref)
                    .map(|&(start, end)| &houses[start..end])
                    .unwrap_or(&[]);
                let blob = encode_street_house_blob_compact(&hn_buf, street_houses)?;
                let (hn_off, hn_len) = if blob.is_empty() {
                    (0u32, 0u32)
                } else {
                    let off = u32::try_from(houses_buf.len())
                        .map_err(|_| FormatError::new("SMGC houses section exceeds u32"))?;
                    let len = u32::try_from(blob.len())
                        .map_err(|_| FormatError::new("SMGC house blob exceeds u32"))?;
                    houses_buf.extend_from_slice(&blob);
                    (off, len)
                };
                streets_buf.extend_from_slice(&norm_off.to_le_bytes());
                streets_buf.extend_from_slice(&norm_len.to_le_bytes());
                streets_buf.extend_from_slice(&disp_len.to_le_bytes());
                streets_buf.extend_from_slice(&disp_off.to_le_bytes());
                streets_buf.extend_from_slice(&pc_off.to_le_bytes());
                streets_buf.push(pc_len);
                streets_buf.push(street.reserved1);
                streets_buf.extend_from_slice(&street.reserved2.to_le_bytes());
                streets_buf.extend_from_slice(&(street.lat_e6 as u32).to_le_bytes());
                streets_buf.extend_from_slice(&(street.lon_e6 as u32).to_le_bytes());
                streets_buf.extend_from_slice(&hn_off.to_le_bytes());
                streets_buf.extend_from_slice(&hn_len.to_le_bytes());
                total_streets = total_streets
                    .checked_add(1)
                    .ok_or_else(|| FormatError::new("SMGC street count overflow"))?;
            }
        }
        let street_count = total_streets - street_start;
        total_addresses = total_addresses
            .checked_add(place.address_count as u64)
            .ok_or_else(|| FormatError::new("SMGC address count overflow"))?;
        places_buf.extend_from_slice(&name_off.to_le_bytes());
        places_buf.extend_from_slice(&name_len.to_le_bytes());
        places_buf.push(place.admin_level);
        places_buf.push(place.flags);
        places_buf.extend_from_slice(&place.population.to_le_bytes());
        places_buf.extend_from_slice(&place.address_count.to_le_bytes());
        places_buf.extend_from_slice(&(place.lat_e6 as u32).to_le_bytes());
        places_buf.extend_from_slice(&(place.lon_e6 as u32).to_le_bytes());
        places_buf.extend_from_slice(&street_start.to_le_bytes());
        places_buf.extend_from_slice(&street_count.to_le_bytes());
        let place_index = place_index as u32;
        for alias_key in &place.alias_keys {
            let alias = aliases
                .get(alias_key)
                .ok_or_else(|| FormatError::new("place references missing alias key"))?;
            let (norm_off, norm_len) = pool.intern(&alias.norm, 65535)?;
            let (disp_off, disp_len) = pool.intern(&alias.display, 65535)?;
            let norm_len = u16::try_from(norm_len)
                .map_err(|_| FormatError::new("alias norm exceeds SMGC u16 length"))?;
            let disp_len = u16::try_from(disp_len)
                .map_err(|_| FormatError::new("alias display exceeds SMGC u16 length"))?;
            aliases_buf_entries.push((
                alias.norm.as_bytes().to_vec(),
                place_index,
                norm_off,
                norm_len as u32,
                disp_len as u32,
                disp_off,
            ));
        }
    }
    aliases_buf_entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut aliases_buf = Vec::with_capacity(aliases_buf_entries.len() * SMGC_ALIAS_SIZE);
    for (_, place_idx, norm_off, norm_len, disp_len, disp_off) in aliases_buf_entries {
        aliases_buf.extend_from_slice(&norm_off.to_le_bytes());
        aliases_buf.extend_from_slice(&(norm_len as u16).to_le_bytes());
        aliases_buf.extend_from_slice(&(disp_len as u16).to_le_bytes());
        aliases_buf.extend_from_slice(&disp_off.to_le_bytes());
        aliases_buf.extend_from_slice(&place_idx.to_le_bytes());
    }

    let strings_bytes = pool.buf;
    let pad_len = (4 - (strings_bytes.len() % 4)) % 4;
    let strings_padded_len = strings_bytes.len() + pad_len;
    let strings_off = SMGC_HEADER_LEN;
    let places_off = strings_off
        .checked_add(strings_padded_len)
        .ok_or_else(|| FormatError::new("SMGC places offset overflow"))?;
    let aliases_off = places_off
        .checked_add(places_buf.len())
        .ok_or_else(|| FormatError::new("SMGC aliases offset overflow"))?;
    let streets_off = aliases_off
        .checked_add(aliases_buf.len())
        .ok_or_else(|| FormatError::new("SMGC streets offset overflow"))?;
    let houses_off = streets_off
        .checked_add(streets_buf.len())
        .ok_or_else(|| FormatError::new("SMGC houses offset overflow"))?;
    let total_len = houses_off
        .checked_add(houses_buf.len())
        .ok_or_else(|| FormatError::new("SMGC total length overflow"))?;
    let payload_len = total_len
        .checked_sub(SMGC_HEADER_LEN)
        .ok_or_else(|| FormatError::new("SMGC total length overflow"))?;
    let to_u32 = |v: usize, label: &str| -> Result<u32, FormatError> {
        u32::try_from(v).map_err(|_| FormatError::new(format!("SMGC {label} exceeds u32")))
    };
    let strings_off_u32 = to_u32(strings_off, "strings offset")?;
    let strings_len_u32 = to_u32(strings_bytes.len(), "strings length")?;
    let places_off_u32 = to_u32(places_off, "places offset")?;
    let aliases_off_u32 = to_u32(aliases_off, "aliases offset")?;
    let streets_off_u32 = to_u32(streets_off, "streets offset")?;
    let houses_off_u32 = to_u32(houses_off, "houses offset")?;
    let houses_len_u32 = to_u32(houses_buf.len(), "houses length")?;
    let total_len_u32 = to_u32(total_len, "file length")?;
    let _ = total_len_u32;
    let place_count_u32 = to_u32(places.len(), "place count")?;
    let alias_count_u32 = to_u32(aliases.len(), "alias count")?;
    let street_count_u32 = total_streets;
    let address_count_u32 = u32::try_from(total_addresses)
        .map_err(|_| FormatError::new("SMGC address count exceeds u32"))?;

    sink.begin(payload_len)?;
    let mut crc_state = 0xFFFF_FFFFu32;
    let mut written = 0usize;
    let mut emit = |data: &[u8]| -> Result<(), FormatError> {
        crc_state = crc32_update(crc_state, data);
        written = written
            .checked_add(data.len())
            .ok_or_else(|| FormatError::new("SMGC payload length overflow"))?;
        sink.write_payload(data)
    };
    emit(&strings_bytes)?;
    if pad_len > 0 {
        emit(&[0u8; 4][..pad_len])?;
    }
    emit(&places_buf)?;
    emit(&aliases_buf)?;
    emit(&streets_buf)?;
    emit(&houses_buf)?;
    if written != payload_len {
        return Err(FormatError::new("SMGC payload length mismatch"));
    }
    let crc = !crc_state;
    let mut header_vec = Vec::with_capacity(SMGC_HEADER_LEN);
    header_vec.extend_from_slice(b"SMGC");
    header_vec.extend_from_slice(&1u32.to_le_bytes());
    header_vec.extend_from_slice(&header.smgc_flags.to_le_bytes());
    header_vec.extend_from_slice(&crc.to_le_bytes());
    header_vec.extend_from_slice(&place_count_u32.to_le_bytes());
    header_vec.extend_from_slice(&alias_count_u32.to_le_bytes());
    header_vec.extend_from_slice(&street_count_u32.to_le_bytes());
    header_vec.extend_from_slice(&address_count_u32.to_le_bytes());
    header_vec.extend_from_slice(&strings_off_u32.to_le_bytes());
    header_vec.extend_from_slice(&strings_len_u32.to_le_bytes());
    header_vec.extend_from_slice(&places_off_u32.to_le_bytes());
    header_vec.extend_from_slice(&aliases_off_u32.to_le_bytes());
    header_vec.extend_from_slice(&streets_off_u32.to_le_bytes());
    header_vec.extend_from_slice(&houses_off_u32.to_le_bytes());
    header_vec.extend_from_slice(&houses_len_u32.to_le_bytes());
    header_vec.extend_from_slice(&header.smgc_reserved.to_le_bytes());
    let header_bytes: [u8; SMGC_HEADER_LEN] = header_vec
        .try_into()
        .map_err(|_| FormatError::new("SMGC header length mismatch"))?;
    sink.finish(&header_bytes)
}
