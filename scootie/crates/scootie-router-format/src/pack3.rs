//! Chunked columnar base pack v3 (`SCRPACK3`).
//!
//! Records are sorted by `(kind, key)` and split per record kind into
//! deterministic hash buckets. Each non-empty bucket is encoded as an
//! independent columnar chunk (bit-packed columns, per-chunk dictionaries,
//! derived keys/adjacency/geometry endpoints like pack2) and compressed with
//! its own zstd frame. Cross-kind references use fixed-width stable identifiers
//! derived from the key's low bits (with full-key escapes for collisions), so
//! a record edit or key insertion changes only the chunk holding that record
//! and chunks that reference it.
//!
//! Decoding produces the exact canonical `RawRecord` sequence and root hash
//! of the record set. `PackSummary::file_sha256` is the SHA-256 of the
//! canonical single-file `SCRPACK3` byte stream produced by
//! [`serialize_pack3`] (magic, version, chunk count, flags, chunk table ordered
//! by `(section, ordinal)`, then stored chunk bytes).
//!
//! File container (`serialize_pack3` / `parse_pack3`):
//! `PACK3_MAGIC` (8) | version u32 = 1 | chunk_count u32 | flags u32 = 0 |
//! chunk_count * 64-byte entries `(id u64, raw_len u32, comp_len u32,
//! section u8, reserved [0;3], ordinal u32, offset u64, sha256 [32])` |
//! concatenated stored zstd chunk bytes. Chunk `sha256` is the SHA-256 of the
//! stored compressed bytes; `raw_len` is the uncompressed chunk length.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::codec::RawRecord;
use crate::model::*;
use crate::pack::{PackSummary, RecordCounts};
use crate::FormatError;

pub const PACK3_MAGIC: &[u8; 8] = b"SCRPACK3";
/// File container version stored in the `SCRPACK3` single-file header.
pub const PACK3_FILE_VERSION: u32 = 3;
const PACK3_VERSION: u32 = PACK3_FILE_VERSION;
const PACK3_PRE_LLINDEX_VERSION: u32 = 2;
const PACK3_HEADER_LEN: usize = 20;
const PACK3_ENTRY_LEN: usize = 64;
const SECTION_COUNT: usize = 6;
const ZSTD_LEVEL: i32 = 12;
const MAX_CHUNK_RAW: usize = 64 * 1024 * 1024;
const MAX_RECORDS: usize = 1_000_000_000;
const NO_IDX: u32 = u32::MAX;

const NAME_BUCKET_BITS: u8 = 4;
const NODE_BUCKET_BITS: u8 = 12;
const EDGE_BUCKET_BITS: u8 = 12;
const GEOM_BUCKET_BITS: u8 = 12;
const VIA_BUCKET_BITS: u8 = 0;
const SPATIAL_BUCKET_BITS: u8 = 0;

const NAME_ID_BITS: u8 = 22;
const NODE_ID_BITS: u8 = 24;
const GEOM_ID_BITS: u8 = 24;
const EDGE_ID_BITS: u8 = 24;

const CHUNK_HEADER_FIXED: usize = 32;

const NAME_COLS: usize = 5;
const NODE_COLS: usize = 9;
const EDGE_PRE_LLINDEX_COLS: usize = 30;
const EDGE_COLS: usize = 31;
const GEOM_COLS: usize = 9;
const VIA_COLS: usize = 4;
const SPATIAL_COLS: usize = 3;

const NAME_STATE: usize = 0;
const NAME_EXC: usize = 1;
const NAME_LENS: usize = 2;
const NAME_TEXT: usize = 3;
const NAME_FALLBACK: usize = 4;

const NODE_KEYS: usize = 0;
const NODE_LAT: usize = 1;
const NODE_LON: usize = 2;
const NODE_DENSITY: usize = 3;
const NODE_FLAGS: usize = 4;
const NODE_DERIVED: usize = 5;
const NODE_FALLBACK_LISTS: usize = 6;
const NODE_TURNS: usize = 7;
const NODE_FALLBACK: usize = 8;

const EDGE_KEY_DERIVED: usize = 0;
const EDGE_KEY_EXCEPTIONS: usize = 1;
const EDGE_FROM: usize = 2;
const EDGE_FROM_ESC: usize = 3;
const EDGE_TO: usize = 4;
const EDGE_TO_ESC: usize = 5;
const EDGE_GEOM_MASK: usize = 6;
const EDGE_GEOM: usize = 7;
const EDGE_GEOM_ESC: usize = 8;
const EDGE_NAME_MASK: usize = 9;
const EDGE_NAME: usize = 10;
const EDGE_NAME_ESC: usize = 11;
const EDGE_REF_MASK: usize = 12;
const EDGE_REF: usize = 13;
const EDGE_REF_ESC: usize = 14;
const EDGE_WAY_DICT: usize = 15;
const EDGE_WAY_INDEX: usize = 16;
const EDGE_SPEED: usize = 17;
const EDGE_LIMIT: usize = 18;
const EDGE_LENGTH: usize = 19;
const EDGE_GRADE: usize = 20;
const EDGE_CLASS: usize = 21;
const EDGE_USE: usize = 22;
const EDGE_SURFACE: usize = 23;
const EDGE_DENSITY: usize = 24;
const EDGE_FLAGS: usize = 25;
const EDGE_ACCESS_FORWARD: usize = 26;
const EDGE_ACCESS_REVERSE: usize = 27;
const EDGE_REVERSED: usize = 28;
const EDGE_LLINDEX: usize = 29;
const EDGE_FALLBACK: usize = 30;
const EDGE_PRE_LLINDEX_FALLBACK: usize = 29;

const GEOM_COUNTS: usize = 0;
const GEOM_DERIVED: usize = 1;
const GEOM_LAT: usize = 2;
const GEOM_LON: usize = 3;
const GEOM_KEY_BITS: usize = 4;
const GEOM_KEY_EXC: usize = 5;
const GEOM_ID_VALUES: usize = 6;
const GEOM_ID_ESCAPES: usize = 7;
const GEOM_FALLBACK: usize = 8;

const VIA_KEYS: usize = 0;
const VIA_KINDS: usize = 1;
const VIA_LISTS: usize = 2;
const VIA_FALLBACK: usize = 3;

const SPATIAL_KEYS: usize = 0;
const SPATIAL_LISTS: usize = 1;
const SPATIAL_FALLBACK: usize = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pack3Chunk {
    pub id: u64,
    pub bytes: Vec<u8>,
    pub raw_len: u32,
    pub sha256: [u8; 32],
    pub section: u8,
    pub ordinal: u32,
}

#[derive(Clone, Debug)]
pub struct EncodedPack3 {
    pub chunks: Vec<Pack3Chunk>,
    pub summary: PackSummary,
}

// ---------------------------------------------------------------------------
// Primitive encoding helpers

fn varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn zigzag(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

fn unzigzag(v: u64) -> i64 {
    ((v >> 1) as i64) ^ -((v & 1) as i64)
}

fn bits_needed(max: u64) -> u8 {
    if max == 0 {
        0
    } else {
        64 - max.leading_zeros() as u8
    }
}

fn bitpack_len(count: usize, width: u8) -> Result<usize, FormatError> {
    if width > 64 {
        return Err(FormatError::new("invalid bit width"));
    }
    let bits = (count as u64)
        .checked_mul(u64::from(width))
        .ok_or_else(|| FormatError::new("bit-packed column length overflow"))?;
    let bytes = bits.div_ceil(8);
    usize::try_from(bytes).map_err(|_| FormatError::new("bit-packed column too large"))
}

fn bitset_len(count: usize) -> usize {
    count.div_ceil(8)
}

fn set_bit(buf: &mut [u8], index: usize) {
    buf[index >> 3] |= 1 << (index & 7);
}

fn get_bit(buf: &[u8], index: usize) -> bool {
    (buf[index >> 3] >> (index & 7)) & 1 != 0
}

fn validate_bitset(buf: &[u8], count: usize) -> Result<(), FormatError> {
    if buf.len() != bitset_len(count) {
        return Err(FormatError::new("bitmap column length mismatch"));
    }
    let rem = count & 7;
    if rem != 0 {
        let pad_mask = !((1u8 << rem) - 1);
        if buf[buf.len() - 1] & pad_mask != 0 {
            return Err(FormatError::new("bitmap padding bits are set"));
        }
    }
    Ok(())
}

fn popcount(bits: &[u8]) -> usize {
    bits.iter().map(|b| b.count_ones() as usize).sum()
}

struct RawFallbackWriter {
    flags: Vec<u8>,
    count: u64,
    raw: Vec<u8>,
}

impl RawFallbackWriter {
    fn new(record_count: usize) -> Self {
        Self {
            flags: vec![0; bitset_len(record_count)],
            count: 0,
            raw: Vec::new(),
        }
    }

    fn mark(&mut self, index: usize, payload: &[u8]) {
        set_bit(&mut self.flags, index);
        self.count += 1;
        varint(&mut self.raw, payload.len() as u64);
        self.raw.extend_from_slice(payload);
    }

    fn finish(self) -> Vec<u8> {
        let mut out = Vec::new();
        varint(&mut out, self.count);
        if self.count > 0 {
            out.extend_from_slice(&self.flags);
            out.extend_from_slice(&self.raw);
        }
        out
    }
}

struct RawFallbackReader<'a> {
    flags: Option<&'a [u8]>,
    cursor: Cursor<'a>,
    remaining: usize,
}

impl<'a> RawFallbackReader<'a> {
    fn new(data: &'a [u8], record_count: usize) -> Result<Self, FormatError> {
        let mut cursor = Cursor::new(data);
        let count_u64 = cursor.var_u64()?;
        let count = usize::try_from(count_u64)
            .map_err(|_| FormatError::new("raw fallback count too large"))?;
        if count > record_count {
            return Err(FormatError::new("raw fallback count exceeds records"));
        }
        if count == 0 {
            cursor.finish()?;
            return Ok(Self {
                flags: None,
                cursor,
                remaining: 0,
            });
        }
        let flags = cursor.take(bitset_len(record_count))?;
        validate_bitset(flags, record_count)?;
        if popcount(flags) != count {
            return Err(FormatError::new("raw fallback bitmap count mismatch"));
        }
        Ok(Self {
            flags: Some(flags),
            cursor,
            remaining: count,
        })
    }

    fn is_fallback(&self, index: usize) -> bool {
        self.flags.is_some_and(|flags| get_bit(flags, index))
    }

    fn next_payload(&mut self) -> Result<Vec<u8>, FormatError> {
        if self.remaining == 0 {
            return Err(FormatError::new("missing raw fallback payload"));
        }
        let len_u64 = self.cursor.var_u64()?;
        let len = usize::try_from(len_u64)
            .map_err(|_| FormatError::new("raw fallback payload too large"))?;
        let bytes = self.cursor.take(len)?.to_vec();
        self.remaining -= 1;
        Ok(bytes)
    }

    fn finish(&self) -> Result<(), FormatError> {
        if self.remaining != 0 {
            return Err(FormatError::new("unused raw fallback payloads"));
        }
        self.cursor.finish()
    }
}

struct BitWriter {
    out: Vec<u8>,
    buf: u128,
    bits: u32,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            buf: 0,
            bits: 0,
        }
    }

    fn write(&mut self, value: u64, width: u8) {
        if width == 0 {
            return;
        }
        let masked = if width == 64 {
            value
        } else {
            value & ((1u64 << width) - 1)
        };
        self.buf |= (masked as u128) << self.bits;
        self.bits += u32::from(width);
        while self.bits >= 8 {
            self.out.push((self.buf & 0xff) as u8);
            self.buf >>= 8;
            self.bits -= 8;
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            self.out.push((self.buf & 0xff) as u8);
        }
        self.out
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u128,
    bits: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            buf: 0,
            bits: 0,
        }
    }

    fn read(&mut self, width: u8) -> Result<u64, FormatError> {
        if width == 0 {
            return Ok(0);
        }
        if width > 64 {
            return Err(FormatError::new("invalid bit width"));
        }
        while self.bits < u32::from(width) {
            if self.pos >= self.data.len() {
                return Err(FormatError::new("truncated bit-packed column"));
            }
            self.buf |= (self.data[self.pos] as u128) << self.bits;
            self.pos += 1;
            self.bits += 8;
        }
        let mask = if width == 64 {
            u64::MAX
        } else {
            (1u64 << width) - 1
        };
        let value = (self.buf as u64) & mask;
        self.buf >>= u32::from(width);
        self.bits -= u32::from(width);
        Ok(value)
    }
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
            .ok_or_else(|| FormatError::new("column length overflow"))?;
        if end > self.data.len() {
            return Err(FormatError::new("truncated column"));
        }
        let out = &self.data[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn u64(&mut self) -> Result<u64, FormatError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn var_u64(&mut self) -> Result<u64, FormatError> {
        let mut value = 0u64;
        for i in 0..10u32 {
            if self.pos >= self.data.len() {
                return Err(FormatError::new("truncated varint"));
            }
            let byte = self.data[self.pos];
            self.pos += 1;
            if i == 9 {
                if byte > 1 {
                    return Err(FormatError::new("varint overflow"));
                }
                value |= (byte as u64) << 63;
                if byte & 0x80 != 0 {
                    return Err(FormatError::new("varint overflow"));
                }
                return Ok(value);
            }
            value |= ((byte & 0x7f) as u64) << (i * 7);
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(FormatError::new("varint overflow"))
    }

    fn finish(&self) -> Result<(), FormatError> {
        if self.pos == self.data.len() {
            Ok(())
        } else {
            Err(FormatError::new("trailing bytes in column"))
        }
    }
}

fn encode_sorted_keys(keys: &[u64]) -> Result<Vec<u8>, FormatError> {
    let mut out = Vec::new();
    if keys.is_empty() {
        return Ok(out);
    }
    out.extend_from_slice(&keys[0].to_le_bytes());
    let mut prev = keys[0];
    for &key in &keys[1..] {
        if key <= prev {
            return Err(FormatError::new("duplicate or unsorted record key"));
        }
        varint(&mut out, key - prev);
        prev = key;
    }
    Ok(out)
}

fn decode_sorted_keys(data: &[u8], count: usize) -> Result<Vec<u64>, FormatError> {
    if count == 0 {
        if !data.is_empty() {
            return Err(FormatError::new("unexpected bytes in empty key column"));
        }
        return Ok(Vec::new());
    }
    if data.len() < count + 7 {
        return Err(FormatError::new("key column is shorter than record count"));
    }
    let mut cursor = Cursor::new(data);
    let mut keys = Vec::with_capacity(count.min(1_000_000));
    let mut prev = cursor.u64()?;
    keys.push(prev);
    for _ in 1..count {
        let delta = cursor.var_u64()?;
        if delta == 0 {
            return Err(FormatError::new("duplicate record key"));
        }
        prev = prev
            .checked_add(delta)
            .ok_or_else(|| FormatError::new("record key overflow"))?;
        keys.push(prev);
    }
    cursor.finish()?;
    Ok(keys)
}

fn decode_way_ids(data: &[u8]) -> Result<Vec<u64>, FormatError> {
    if data.is_empty() {
        return Ok(Vec::new());
    }
    let mut cursor = Cursor::new(data);
    let first = cursor.u64()?;
    let mut ways = vec![first];
    let mut prev = first;
    while cursor.remaining() > 0 {
        let delta = cursor.var_u64()?;
        if delta == 0 {
            return Err(FormatError::new("duplicate way id in dictionary"));
        }
        prev = prev
            .checked_add(delta)
            .ok_or_else(|| FormatError::new("way id overflow"))?;
        ways.push(prev);
    }
    Ok(ways)
}

pub(crate) fn derive_content_key(tag: &[u8], content: &[u8]) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update((tag.len() as u64).to_le_bytes());
    hasher.update(tag);
    hasher.update((content.len() as u64).to_le_bytes());
    hasher.update(content);
    let digest = hasher.finalize();
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&digest[..8]);
    let key = u64::from_le_bytes(raw);
    if key == 0 {
        1
    } else {
        key
    }
}

pub(crate) fn derive_edge_key(way_id: u64, from: u64, to: u64, reversed: bool) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(4u64.to_le_bytes());
    hasher.update(b"edge");
    hasher.update(8u64.to_le_bytes());
    hasher.update(way_id.to_le_bytes());
    hasher.update(8u64.to_le_bytes());
    hasher.update(from.to_le_bytes());
    hasher.update(8u64.to_le_bytes());
    hasher.update(to.to_le_bytes());
    hasher.update(1u64.to_le_bytes());
    hasher.update([u8::from(reversed)]);
    hasher.update(4u64.to_le_bytes());
    hasher.update(0u32.to_le_bytes());
    let digest = hasher.finalize();
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&digest[..8]);
    let key = u64::from_le_bytes(raw);
    if key == 0 {
        1
    } else {
        key
    }
}

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

fn zstd_compress(data: &[u8], level: i32) -> Result<Vec<u8>, FormatError> {
    let mut encoder = zstd::stream::Encoder::new(Vec::new(), level)
        .map_err(|e| FormatError::new(format!("zstd init: {e}")))?;
    encoder
        .include_checksum(true)
        .map_err(|e| FormatError::new(format!("zstd checksum: {e}")))?;
    encoder
        .write_all(data)
        .map_err(|e| FormatError::new(format!("zstd compress: {e}")))?;
    encoder
        .finish()
        .map_err(|e| FormatError::new(format!("zstd finish: {e}")))
}

fn zstd_decompress_exact(
    compressed: &[u8],
    raw_len: u64,
    max_len: usize,
    label: &str,
) -> Result<Vec<u8>, FormatError> {
    if raw_len > max_len as u64 {
        return Err(FormatError::new(format!("{label} length is unreasonable")));
    }
    let expected = raw_len as usize;
    let mut decoder = zstd::stream::read::Decoder::new(compressed)
        .map_err(|e| FormatError::new(format!("zstd decoder init: {e}")))?;
    let mut limited = (&mut decoder).take(raw_len + 1);
    let mut out = Vec::with_capacity(expected.min(64 * 1024));
    limited
        .read_to_end(&mut out)
        .map_err(|e| FormatError::new(format!("zstd decompress: {e}")))?;
    if out.len() != expected {
        return Err(FormatError::new(format!(
            "{label} decompressed length {} does not match header {expected}",
            out.len()
        )));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Bucketing and stable cross-chunk references

fn bucket_bits(kind: RecordKind) -> u8 {
    match kind {
        RecordKind::Name => NAME_BUCKET_BITS,
        RecordKind::Node => NODE_BUCKET_BITS,
        RecordKind::Edge => EDGE_BUCKET_BITS,
        RecordKind::Geometry => GEOM_BUCKET_BITS,
        RecordKind::ViaRestriction => VIA_BUCKET_BITS,
        RecordKind::Spatial => SPATIAL_BUCKET_BITS,
    }
}

fn mix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn bucket_of_key(key: u64, bits: u8) -> u16 {
    if bits == 0 {
        0
    } else {
        (mix64(key) & ((1u64 << bits) - 1)) as u16
    }
}

const SPATIAL_CELL_E7: i32 = 250_000;

fn spatial_bucket(lat: i32, lon: i32, bits: u8) -> u16 {
    if bits == 0 {
        return 0;
    }
    let lat_bits = bits / 2;
    let lon_bits = bits - lat_bits;
    let lat_mask = (1i64 << lat_bits) - 1;
    let lon_mask = (1i64 << lon_bits) - 1;
    let cell_lat = (lat.div_euclid(SPATIAL_CELL_E7) as i64) & lat_mask;
    let cell_lon = (lon.div_euclid(SPATIAL_CELL_E7) as i64) & lon_mask;
    ((cell_lat << lon_bits) | cell_lon) as u16
}

fn stable_sentinel(bits: u8) -> u32 {
    (1u32 << bits) - 1
}

struct StableEncoder {
    bits: u8,
    sentinel: u32,
    members: HashSet<u64>,
    counts: HashMap<u32, u32>,
}

impl StableEncoder {
    fn new(keys: &[u64], bits: u8) -> Self {
        let sentinel = stable_sentinel(bits);
        let mask = (1u64 << bits) - 1;
        let mut members = HashSet::with_capacity(keys.len());
        let mut counts: HashMap<u32, u32> = HashMap::with_capacity(keys.len());
        for &key in keys {
            members.insert(key);
            let low = (key & mask) as u32;
            if low != sentinel {
                *counts.entry(low).or_insert(0) += 1;
            }
        }
        Self {
            bits,
            sentinel,
            members,
            counts,
        }
    }

    fn contains(&self, key: u64) -> bool {
        self.members.contains(&key)
    }

    fn id_for(&self, key: u64) -> Option<u32> {
        if !self.members.contains(&key) {
            return None;
        }
        let mask = (1u64 << self.bits) - 1;
        let low = (key & mask) as u32;
        if low == self.sentinel || self.counts.get(&low).copied().unwrap_or(0) != 1 {
            None
        } else {
            Some(low)
        }
    }
}

struct StableResolver {
    bits: u8,
    sentinel: u32,
    map: HashMap<u32, u64>,
}

impl StableResolver {
    fn from_keys(keys: &[u64], bits: u8) -> Self {
        let sentinel = stable_sentinel(bits);
        let mask = (1u64 << bits) - 1;
        let mut counts: HashMap<u32, u32> = HashMap::with_capacity(keys.len());
        for &key in keys {
            let low = (key & mask) as u32;
            if low != sentinel {
                *counts.entry(low).or_insert(0) += 1;
            }
        }
        let mut map = HashMap::with_capacity(keys.len());
        for &key in keys {
            let low = (key & mask) as u32;
            if low != sentinel && counts.get(&low).copied().unwrap_or(0) == 1 {
                map.insert(low, key);
            }
        }
        Self {
            bits,
            sentinel,
            map,
        }
    }

    fn resolve_id(&self, value: u32) -> Result<u64, FormatError> {
        self.map
            .get(&value)
            .copied()
            .ok_or_else(|| FormatError::new("unresolved stable reference id"))
    }
}

#[derive(Clone, Copy)]
enum RawRef {
    Id(u32),
    Escaped(u64),
}

fn write_stable_value(bw: &mut BitWriter, escapes: &mut Vec<u8>, key: u64, ids: &StableEncoder) {
    match ids.id_for(key) {
        Some(id) => bw.write(id as u64, ids.bits),
        None => {
            bw.write(ids.sentinel as u64, ids.bits);
            escapes.extend_from_slice(&key.to_le_bytes());
        }
    }
}

fn write_forced_escape(bw: &mut BitWriter, escapes: &mut Vec<u8>, key: u64, ids: &StableEncoder) {
    bw.write(ids.sentinel as u64, ids.bits);
    escapes.extend_from_slice(&key.to_le_bytes());
}

struct StableRefEncoder {
    mask: Vec<u8>,
    bw: BitWriter,
    escapes: Vec<u8>,
}

impl StableRefEncoder {
    fn new(count: usize) -> Self {
        Self {
            mask: vec![0; bitset_len(count)],
            bw: BitWriter::new(),
            escapes: Vec::new(),
        }
    }

    fn push(&mut self, index: usize, key: u64, ids: &StableEncoder) {
        if key == 0 {
            return;
        }
        set_bit(&mut self.mask, index);
        write_stable_value(&mut self.bw, &mut self.escapes, key, ids);
    }

    fn finish(self) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        (self.mask, self.bw.finish(), self.escapes)
    }
}

struct SparseStableReader<'a> {
    mask: &'a [u8],
    bw: BitReader<'a>,
    escapes: Cursor<'a>,
    bits: u8,
    sentinel: u32,
    index: usize,
    count: usize,
}

impl<'a> SparseStableReader<'a> {
    fn new(
        mask: &'a [u8],
        values: &'a [u8],
        escapes: &'a [u8],
        count: usize,
        bits: u8,
    ) -> Result<Self, FormatError> {
        validate_bitset(mask, count)?;
        let nonzero = popcount(mask);
        if values.len() != bitpack_len(nonzero, bits)? {
            return Err(FormatError::new("sparse reference column length mismatch"));
        }
        Ok(Self {
            mask,
            bw: BitReader::new(values),
            escapes: Cursor::new(escapes),
            bits,
            sentinel: stable_sentinel(bits),
            index: 0,
            count,
        })
    }

    fn next_raw(&mut self) -> Result<Option<RawRef>, FormatError> {
        if self.index >= self.count {
            return Err(FormatError::new("sparse reference column exhausted"));
        }
        let i = self.index;
        self.index += 1;
        if !get_bit(self.mask, i) {
            return Ok(None);
        }
        let value = self.bw.read(self.bits)? as u32;
        if value == self.sentinel {
            Ok(Some(RawRef::Escaped(self.escapes.u64()?)))
        } else {
            Ok(Some(RawRef::Id(value)))
        }
    }

    fn finish(&self) -> Result<(), FormatError> {
        if self.index != self.count {
            return Err(FormatError::new("sparse reference column under-read"));
        }
        self.escapes.finish()
    }
}

fn resolve_required_ref(
    bw: &mut BitReader<'_>,
    escapes: &mut Cursor<'_>,
    resolver: &StableResolver,
) -> Result<u64, FormatError> {
    let value = bw.read(resolver.bits)? as u32;
    if value == resolver.sentinel {
        Ok(escapes.u64()?)
    } else {
        resolver.resolve_id(value)
    }
}

fn resolve_sparse_ref(raw: RawRef, resolver: &StableResolver) -> Result<u64, FormatError> {
    match raw {
        RawRef::Id(value) => resolver.resolve_id(value),
        RawRef::Escaped(key) => Ok(key),
    }
}

fn encode_edge_list(out: &mut Vec<u8>, keys: &[u64], ids: &StableEncoder) {
    varint(out, keys.len() as u64);
    for &key in keys {
        match ids.id_for(key) {
            Some(id) => varint(out, id as u64 + 1),
            None => {
                varint(out, 0);
                out.extend_from_slice(&key.to_le_bytes());
            }
        }
    }
}

fn decode_edge_list(
    cursor: &mut Cursor<'_>,
    resolver: &StableResolver,
) -> Result<Vec<u64>, FormatError> {
    let len_u64 = cursor.var_u64()?;
    let len =
        usize::try_from(len_u64).map_err(|_| FormatError::new("edge list length too large"))?;
    if len > cursor.remaining() {
        return Err(FormatError::new("edge list length exceeds column"));
    }
    let mut out = Vec::with_capacity(len.min(1024));
    for _ in 0..len {
        let value = cursor.var_u64()?;
        if value == 0 {
            out.push(cursor.u64()?);
        } else {
            let id = u32::try_from(value - 1)
                .map_err(|_| FormatError::new("edge reference id out of range"))?;
            if id == resolver.sentinel {
                return Err(FormatError::new("invalid edge reference id"));
            }
            out.push(resolver.resolve_id(id)?);
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Chunk header and container framing

fn section_col_count(section: u8) -> Result<usize, FormatError> {
    match section {
        1 => Ok(NAME_COLS),
        2 => Ok(NODE_COLS),
        3 => Ok(EDGE_COLS),
        4 => Ok(GEOM_COLS),
        5 => Ok(VIA_COLS),
        6 => Ok(SPATIAL_COLS),
        _ => Err(FormatError::new("invalid pack3 chunk section")),
    }
}

fn section_kind(section: u8) -> Result<RecordKind, FormatError> {
    RecordKind::from_u8(section).ok_or_else(|| FormatError::new("invalid pack3 chunk section"))
}

struct ChunkHeader<'a> {
    bucket: u16,
    section_records: u64,
    record_count: usize,
    columns: Vec<&'a [u8]>,
    version: u32,
}

fn encode_chunk_raw(
    kind: u8,
    bucket: u16,
    section_records: u64,
    record_count: usize,
    columns: &[Vec<u8>],
) -> Result<Vec<u8>, FormatError> {
    let record_count_u32 = u32::try_from(record_count)
        .map_err(|_| FormatError::new("pack3 chunk has too many records"))?;
    let col_count = u32::try_from(columns.len())
        .map_err(|_| FormatError::new("pack3 chunk has too many columns"))?;
    let mut raw = Vec::new();
    raw.extend_from_slice(PACK3_MAGIC);
    raw.extend_from_slice(&PACK3_VERSION.to_le_bytes());
    raw.push(kind);
    raw.push(0);
    raw.extend_from_slice(&bucket.to_le_bytes());
    // Section-wide counts change every version; keep chunk bytes independent.
    raw.extend_from_slice(&0u64.to_le_bytes());
    let _ = section_records;
    raw.extend_from_slice(&record_count_u32.to_le_bytes());
    raw.extend_from_slice(&col_count.to_le_bytes());
    for col in columns {
        let len = u32::try_from(col.len())
            .map_err(|_| FormatError::new("pack3 chunk column is too large"))?;
        raw.extend_from_slice(&len.to_le_bytes());
    }
    for col in columns {
        raw.extend_from_slice(col);
    }
    if raw.len() > MAX_CHUNK_RAW {
        return Err(FormatError::new("pack3 chunk is too large"));
    }
    Ok(raw)
}

fn parse_chunk_raw<'a>(
    data: &'a [u8],
    expected_kind: u8,
    expected_cols: usize,
) -> Result<ChunkHeader<'a>, FormatError> {
    if data.len() < CHUNK_HEADER_FIXED {
        return Err(FormatError::new("truncated pack3 chunk header"));
    }
    if &data[..8] != PACK3_MAGIC {
        return Err(FormatError::new("bad pack3 chunk magic"));
    }
    let version = u32::from_le_bytes(data[8..12].try_into().unwrap());
    if version != PACK3_VERSION && version != PACK3_PRE_LLINDEX_VERSION {
        return Err(FormatError::new(format!(
            "unsupported pack3 chunk version {version}"
        )));
    }
    let kind = data[12];
    if kind != expected_kind {
        return Err(FormatError::new("pack3 chunk kind does not match section"));
    }
    if data[13] != 0 {
        return Err(FormatError::new("bad pack3 chunk reserved byte"));
    }
    let bucket = u16::from_le_bytes(data[14..16].try_into().unwrap());
    let rec_kind = section_kind(kind)?;
    let bits = bucket_bits(rec_kind);
    if bits == 0 {
        if bucket != 0 {
            return Err(FormatError::new("pack3 chunk bucket out of range"));
        }
    } else if bucket >= (1u16 << bits) {
        return Err(FormatError::new("pack3 chunk bucket out of range"));
    }
    if data[16..24] != [0u8; 8] {
        return Err(FormatError::new("pack3 chunk reserved count is not zero"));
    }
    let section_records = 0u64;
    let record_count_u32 = u32::from_le_bytes(data[24..28].try_into().unwrap());
    let record_count = record_count_u32 as usize;
    if record_count > MAX_RECORDS {
        return Err(FormatError::new("pack3 chunk record count is unreasonable"));
    }
    let col_count = u32::from_le_bytes(data[28..32].try_into().unwrap()) as usize;
    let expected_cols = if kind == RecordKind::Edge as u8 && version == PACK3_PRE_LLINDEX_VERSION {
        EDGE_PRE_LLINDEX_COLS
    } else {
        expected_cols
    };
    if col_count != expected_cols {
        return Err(FormatError::new(format!(
            "pack3 chunk has {col_count} columns, expected {expected_cols}"
        )));
    }
    let table_len = col_count
        .checked_mul(4)
        .ok_or_else(|| FormatError::new("pack3 chunk column table overflow"))?;
    let body_start = CHUNK_HEADER_FIXED
        .checked_add(table_len)
        .ok_or_else(|| FormatError::new("pack3 chunk header overflow"))?;
    if data.len() < body_start {
        return Err(FormatError::new("truncated pack3 chunk column table"));
    }
    let mut lens = Vec::with_capacity(col_count);
    let mut total = 0usize;
    for i in 0..col_count {
        let base = CHUNK_HEADER_FIXED + i * 4;
        let len = u32::from_le_bytes(data[base..base + 4].try_into().unwrap()) as usize;
        total = total
            .checked_add(len)
            .ok_or_else(|| FormatError::new("pack3 chunk column length overflow"))?;
        lens.push(len);
    }
    let body_len = data.len() - body_start;
    if total != body_len {
        return Err(FormatError::new(
            "pack3 chunk column table does not match body",
        ));
    }
    let mut columns = Vec::with_capacity(col_count);
    let mut pos = body_start;
    for len in lens {
        let end = pos + len;
        columns.push(&data[pos..end]);
        pos = end;
    }
    Ok(ChunkHeader {
        bucket,
        section_records,
        record_count,
        columns,
        version,
    })
}

fn chunk_id(section: u8, digest: &[u8; 32], nonce: u64) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(b"SCRPACK3-chunk-id\0");
    hasher.update([section]);
    hasher.update(digest);
    hasher.update(nonce.to_le_bytes());
    let out: [u8; 32] = hasher.finalize().into();
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&out[..8]);
    u64::from_le_bytes(raw)
}

pub fn serialize_pack3(chunks: &[Pack3Chunk]) -> Result<Vec<u8>, FormatError> {
    validate_chunk_set(chunks)?;
    let mut ordered: Vec<&Pack3Chunk> = chunks.iter().collect();
    ordered.sort_by_key(|chunk| (chunk.section, chunk.ordinal));
    let count = u32::try_from(ordered.len())
        .map_err(|_| FormatError::new("too many pack3 chunks"))? as usize;
    let table_len = count
        .checked_mul(PACK3_ENTRY_LEN)
        .ok_or_else(|| FormatError::new("pack3 chunk table too large"))?;
    let body_start = PACK3_HEADER_LEN
        .checked_add(table_len)
        .ok_or_else(|| FormatError::new("pack3 header too large"))?;
    let mut out = Vec::new();
    out.extend_from_slice(PACK3_MAGIC);
    out.extend_from_slice(&PACK3_VERSION.to_le_bytes());
    out.extend_from_slice(&(count as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    let mut offset = body_start as u64;
    for chunk in &ordered {
        let comp_len = u32::try_from(chunk.bytes.len())
            .map_err(|_| FormatError::new("pack3 chunk is too large"))?;
        out.extend_from_slice(&chunk.id.to_le_bytes());
        out.extend_from_slice(&chunk.raw_len.to_le_bytes());
        out.extend_from_slice(&comp_len.to_le_bytes());
        out.push(chunk.section);
        out.extend_from_slice(&[0u8; 3]);
        out.extend_from_slice(&chunk.ordinal.to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&chunk.sha256);
        offset = offset
            .checked_add(u64::from(comp_len))
            .ok_or_else(|| FormatError::new("pack3 size overflow"))?;
    }
    debug_assert_eq!(out.len(), body_start);
    for chunk in ordered {
        out.extend_from_slice(&chunk.bytes);
    }
    Ok(out)
}

fn validate_chunk_set(chunks: &[Pack3Chunk]) -> Result<(), FormatError> {
    let mut ids = HashSet::with_capacity(chunks.len());
    let mut ordinals = HashSet::with_capacity(chunks.len());
    for chunk in chunks {
        if chunk.id == 0 {
            return Err(FormatError::new("pack3 chunk id is zero"));
        }
        if !ids.insert(chunk.id) {
            return Err(FormatError::new("duplicate pack3 chunk id"));
        }
        if chunk.section == 0 || chunk.section as usize > SECTION_COUNT {
            return Err(FormatError::new("invalid pack3 chunk section"));
        }
        if !ordinals.insert((chunk.section, chunk.ordinal)) {
            return Err(FormatError::new("duplicate pack3 chunk ordinal"));
        }
        if chunk.raw_len == 0 || chunk.raw_len as usize > MAX_CHUNK_RAW {
            return Err(FormatError::new("pack3 chunk raw length is unreasonable"));
        }
        if chunk.bytes.is_empty() || chunk.bytes.len() > MAX_CHUNK_RAW + (1 << 20) {
            return Err(FormatError::new(
                "pack3 chunk compressed length is unreasonable",
            ));
        }
        if sha256_bytes(&chunk.bytes) != chunk.sha256 {
            return Err(FormatError::new("pack3 chunk SHA-256 mismatch"));
        }
    }
    Ok(())
}

pub fn parse_pack3(data: &[u8]) -> Result<Vec<Pack3Chunk>, FormatError> {
    if data.len() < PACK3_HEADER_LEN {
        return Err(FormatError::new("pack3 is too short"));
    }
    if &data[..8] != PACK3_MAGIC {
        return Err(FormatError::new("bad pack3 magic"));
    }
    let version = u32::from_le_bytes(data[8..12].try_into().unwrap());
    if version != PACK3_VERSION && version != PACK3_PRE_LLINDEX_VERSION {
        return Err(FormatError::new(format!(
            "unsupported pack3 version {version}"
        )));
    }
    let chunk_count = u32::from_le_bytes(data[12..16].try_into().unwrap()) as usize;
    let reserved = u32::from_le_bytes(data[16..20].try_into().unwrap());
    if reserved != 0 {
        return Err(FormatError::new("unsupported pack3 header flags"));
    }
    let table_len = chunk_count
        .checked_mul(PACK3_ENTRY_LEN)
        .ok_or_else(|| FormatError::new("pack3 chunk table too large"))?;
    let body_start = PACK3_HEADER_LEN
        .checked_add(table_len)
        .ok_or_else(|| FormatError::new("pack3 header too large"))?;
    if data.len() < body_start {
        return Err(FormatError::new("truncated pack3 chunk table"));
    }
    let mut ids = HashSet::new();
    let mut ordinals = HashSet::new();
    let mut chunks = Vec::with_capacity(chunk_count.min(1_000_000));
    let mut expected_offset = body_start;
    for i in 0..chunk_count {
        let base = PACK3_HEADER_LEN + i * PACK3_ENTRY_LEN;
        let id = u64::from_le_bytes(data[base..base + 8].try_into().unwrap());
        let raw_len = u32::from_le_bytes(data[base + 8..base + 12].try_into().unwrap());
        let comp_len_u32 = u32::from_le_bytes(data[base + 12..base + 16].try_into().unwrap());
        let section = data[base + 16];
        if data[base + 17..base + 20] != [0u8; 3] {
            return Err(FormatError::new("bad pack3 chunk entry reserved bytes"));
        }
        let ordinal = u32::from_le_bytes(data[base + 20..base + 24].try_into().unwrap());
        let offset_u64 = u64::from_le_bytes(data[base + 24..base + 32].try_into().unwrap());
        let mut sha256 = [0u8; 32];
        sha256.copy_from_slice(&data[base + 32..base + 64]);
        if id == 0 {
            return Err(FormatError::new("pack3 chunk id is zero"));
        }
        if !ids.insert(id) {
            return Err(FormatError::new("duplicate pack3 chunk id"));
        }
        if section == 0 || section as usize > SECTION_COUNT {
            return Err(FormatError::new("invalid pack3 chunk section"));
        }
        if !ordinals.insert((section, ordinal)) {
            return Err(FormatError::new("duplicate pack3 chunk ordinal"));
        }
        if raw_len == 0 || raw_len as usize > MAX_CHUNK_RAW {
            return Err(FormatError::new("pack3 chunk raw length is unreasonable"));
        }
        let comp_len = comp_len_u32 as usize;
        if comp_len == 0 || comp_len > MAX_CHUNK_RAW + (1 << 20) {
            return Err(FormatError::new(
                "pack3 chunk compressed length is unreasonable",
            ));
        }
        let offset = usize::try_from(offset_u64)
            .map_err(|_| FormatError::new("pack3 chunk offset overflow"))?;
        if offset != expected_offset {
            return Err(FormatError::new("pack3 chunk table does not match layout"));
        }
        let end = offset
            .checked_add(comp_len)
            .ok_or_else(|| FormatError::new("pack3 chunk offset overflow"))?;
        if end > data.len() {
            return Err(FormatError::new("truncated pack3 chunk payload"));
        }
        let bytes = &data[offset..end];
        if sha256_bytes(bytes) != sha256 {
            return Err(FormatError::new("pack3 chunk SHA-256 mismatch"));
        }
        chunks.push(Pack3Chunk {
            id,
            bytes: bytes.to_vec(),
            raw_len,
            sha256,
            section,
            ordinal,
        });
        expected_offset = end;
    }
    if expected_offset != data.len() {
        return Err(FormatError::new(
            "pack3 chunk table does not match file length",
        ));
    }
    Ok(chunks)
}

pub fn write_pack3_file(path: &Path, chunks: &[Pack3Chunk]) -> Result<(), FormatError> {
    let data = serialize_pack3(chunks)?;
    fs::write(path, data).map_err(|e| FormatError::new(format!("write pack3: {e}")))
}

pub fn read_pack3_chunks(path: &Path) -> Result<Vec<Pack3Chunk>, FormatError> {
    let data = fs::read(path).map_err(|e| FormatError::new(format!("read pack3: {e}")))?;
    parse_pack3(&data)
}

// ---------------------------------------------------------------------------
// Shared encoder helpers

struct Csr {
    in_offsets: Vec<u32>,
    in_edges: Vec<u32>,
    out_offsets: Vec<u32>,
    out_edges: Vec<u32>,
}

fn build_csr(node_count: usize, edge_count: usize, from: &[u32], to: &[u32]) -> Csr {
    let mut in_counts = vec![0u32; node_count];
    let mut out_counts = vec![0u32; node_count];
    for i in 0..edge_count {
        if from[i] != NO_IDX {
            out_counts[from[i] as usize] += 1;
        }
        if to[i] != NO_IDX {
            in_counts[to[i] as usize] += 1;
        }
    }
    let mut in_offsets = vec![0u32; node_count + 1];
    let mut out_offsets = vec![0u32; node_count + 1];
    for i in 0..node_count {
        in_offsets[i + 1] = in_offsets[i] + in_counts[i];
        out_offsets[i + 1] = out_offsets[i] + out_counts[i];
    }
    let mut in_edges = vec![0u32; in_offsets[node_count] as usize];
    let mut out_edges = vec![0u32; out_offsets[node_count] as usize];
    let mut in_pos = in_offsets[..node_count].to_vec();
    let mut out_pos = out_offsets[..node_count].to_vec();
    for i in 0..edge_count {
        let ei = i as u32;
        if from[i] != NO_IDX {
            let n = from[i] as usize;
            out_edges[out_pos[n] as usize] = ei;
            out_pos[n] += 1;
        }
        if to[i] != NO_IDX {
            let n = to[i] as usize;
            in_edges[in_pos[n] as usize] = ei;
            in_pos[n] += 1;
        }
    }
    Csr {
        in_offsets,
        in_edges,
        out_offsets,
        out_edges,
    }
}

fn list_matches(keys: &[u64], expected: &[u32], edge_map: &HashMap<u64, u32>) -> bool {
    if keys.len() != expected.len() {
        return false;
    }
    for (key, &exp) in keys.iter().zip(expected.iter()) {
        match edge_map.get(key) {
            Some(&idx) if idx == exp => {}
            _ => return false,
        }
    }
    true
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum GeomIdentity {
    Id(u32),
    Key(u64),
}

fn geom_identity(ids: &StableEncoder, key: u64) -> GeomIdentity {
    match ids.id_for(key) {
        Some(id) => GeomIdentity::Id(id),
        None => GeomIdentity::Key(key),
    }
}

fn group_records<'a>(records: &[&'a RawRecord], bits: u8) -> Vec<Vec<&'a RawRecord>> {
    let count = 1usize << bits;
    let mut groups: Vec<Vec<&'a RawRecord>> = (0..count).map(|_| Vec::new()).collect();
    for rec in records {
        let bucket = bucket_of_key(rec.key, bits) as usize;
        groups[bucket].push(*rec);
    }
    groups
}

fn group_records_by_map<'a>(
    records: &[&'a RawRecord],
    buckets: &HashMap<u64, u16>,
    bits: u8,
) -> Vec<Vec<&'a RawRecord>> {
    let count = 1usize << bits;
    let mut groups: Vec<Vec<&'a RawRecord>> = (0..count).map(|_| Vec::new()).collect();
    for rec in records {
        let bucket = buckets
            .get(&rec.key)
            .copied()
            .unwrap_or_else(|| bucket_of_key(rec.key, bits)) as usize;
        groups[bucket.min(count - 1)].push(*rec);
    }
    groups
}

fn make_map(keys: &[u64]) -> Result<HashMap<u64, u32>, FormatError> {
    if keys.len() > u32::MAX as usize {
        return Err(FormatError::new("too many entities for dense index"));
    }
    Ok(keys
        .iter()
        .enumerate()
        .map(|(i, &k)| (k, i as u32))
        .collect())
}

fn empty_columns(kind: RecordKind) -> Vec<Vec<u8>> {
    let count = match kind {
        RecordKind::Name => NAME_COLS,
        RecordKind::Node => NODE_COLS,
        RecordKind::Edge => EDGE_COLS,
        RecordKind::Geometry => GEOM_COLS,
        RecordKind::ViaRestriction => VIA_COLS,
        RecordKind::Spatial => SPATIAL_COLS,
    };
    let mut cols = vec![Vec::new(); count];
    match kind {
        RecordKind::Name => cols[NAME_FALLBACK] = vec![0],
        RecordKind::Node => cols[NODE_FALLBACK] = vec![0],
        RecordKind::Edge => cols[EDGE_FALLBACK] = vec![0],
        RecordKind::Geometry => cols[GEOM_FALLBACK] = vec![0],
        RecordKind::ViaRestriction => cols[VIA_FALLBACK] = vec![0],
        RecordKind::Spatial => cols[SPATIAL_FALLBACK] = vec![0],
    }
    cols
}

struct SectionEmitter<'a> {
    chunks: &'a mut Vec<Pack3Chunk>,
    seen_ids: &'a mut HashSet<u64>,
    section: u8,
    section_records: u64,
    ordinal: u32,
}

impl<'a> SectionEmitter<'a> {
    fn new(
        chunks: &'a mut Vec<Pack3Chunk>,
        seen_ids: &'a mut HashSet<u64>,
        section: u8,
        section_records: u64,
    ) -> Self {
        Self {
            chunks,
            seen_ids,
            section,
            section_records,
            ordinal: 0,
        }
    }

    fn emit(
        &mut self,
        bucket: u16,
        record_count: usize,
        columns: Vec<Vec<u8>>,
    ) -> Result<(), FormatError> {
        let ordinal = self.ordinal;
        self.ordinal = self
            .ordinal
            .checked_add(1)
            .ok_or_else(|| FormatError::new("too many pack3 chunks in section"))?;
        let section = self.section;
        let raw = encode_chunk_raw(
            section,
            bucket,
            self.section_records,
            record_count,
            &columns,
        )?;
        let digest = sha256_bytes(&raw);
        let mut nonce = 0u64;
        let id = loop {
            let candidate = chunk_id(section, &digest, nonce);
            if candidate != 0 && self.seen_ids.insert(candidate) {
                break candidate;
            }
            nonce = nonce
                .checked_add(1)
                .ok_or_else(|| FormatError::new("pack3 chunk id space exhausted"))?;
        };
        let raw_len =
            u32::try_from(raw.len()).map_err(|_| FormatError::new("pack3 chunk is too large"))?;
        let bytes = zstd_compress(&raw, ZSTD_LEVEL)?;
        let sha256 = sha256_bytes(&bytes);
        self.chunks.push(Pack3Chunk {
            id,
            bytes,
            raw_len,
            sha256,
            section,
            ordinal,
        });
        Ok(())
    }
}

fn encode_name_chunks(
    records: &[&RawRecord],
    chunks: &mut Vec<Pack3Chunk>,
    seen: &mut HashSet<u64>,
) -> Result<(), FormatError> {
    let total = records.len() as u64;
    let mut emitter = SectionEmitter::new(chunks, seen, 1, total);
    if records.is_empty() {
        emitter.emit(0, 0, empty_columns(RecordKind::Name))?;
        return Ok(());
    }
    for (bucket, rows) in group_records(records, NAME_BUCKET_BITS)
        .into_iter()
        .enumerate()
    {
        if rows.is_empty() {
            continue;
        }
        let count = rows.len();
        let mut state = BitWriter::new();
        let mut exc = Vec::new();
        let mut lens = Vec::new();
        let mut text = Vec::new();
        let mut fallback = RawFallbackWriter::new(count);
        for (i, rec) in rows.iter().enumerate() {
            match NameRecord::decode(&rec.payload) {
                Ok(name) => {
                    let text_bytes = name.text.as_bytes();
                    let name_hash = derive_content_key(b"name", text_bytes);
                    let st = if name_hash == rec.key {
                        1u64
                    } else if derive_content_key(b"ref", text_bytes) == rec.key {
                        2u64
                    } else {
                        exc.extend_from_slice(&rec.key.to_le_bytes());
                        0u64
                    };
                    state.write(st, 2);
                    varint(&mut lens, text_bytes.len() as u64);
                    text.extend_from_slice(text_bytes);
                }
                Err(_) => {
                    fallback.mark(i, &rec.payload);
                    state.write(0, 2);
                    exc.extend_from_slice(&rec.key.to_le_bytes());
                    varint(&mut lens, 0);
                }
            }
        }
        emitter.emit(
            bucket as u16,
            count,
            vec![state.finish(), exc, lens, text, fallback.finish()],
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)] // pack3 node encoder needs all section context
fn encode_node_chunks(
    records: &[&RawRecord],
    node_buckets: &HashMap<u64, u16>,
    node_map: &HashMap<u64, u32>,
    csr: &Csr,
    edge_map: &HashMap<u64, u32>,
    edge_ids: &StableEncoder,
    chunks: &mut Vec<Pack3Chunk>,
    seen: &mut HashSet<u64>,
) -> Result<(), FormatError> {
    let total = records.len() as u64;
    let mut emitter = SectionEmitter::new(chunks, seen, 2, total);
    if records.is_empty() {
        emitter.emit(0, 0, empty_columns(RecordKind::Node))?;
        return Ok(());
    }
    for (bucket, rows) in group_records_by_map(records, node_buckets, NODE_BUCKET_BITS)
        .into_iter()
        .enumerate()
    {
        if rows.is_empty() {
            continue;
        }
        let count = rows.len();
        let mut keys = Vec::with_capacity(count);
        for rec in &rows {
            keys.push(rec.key);
        }
        let keys_col = encode_sorted_keys(&keys)?;
        let mut lat_col = Vec::new();
        let mut lon_col = Vec::new();
        let mut density_col = Vec::with_capacity(count);
        let mut flags_col = Vec::new();
        let mut derived_bits = vec![0u8; bitset_len(count)];
        let mut fallback_lists = Vec::new();
        let mut turn_col = Vec::new();
        let mut raw_fallback = RawFallbackWriter::new(count);
        let mut prev_lat = 0i64;
        let mut prev_lon = 0i64;
        for (i, rec) in rows.iter().enumerate() {
            let node = match NodeRecord::decode(rec.key, &rec.payload) {
                Ok(node) => node,
                Err(_) => {
                    raw_fallback.mark(i, &rec.payload);
                    varint(&mut lat_col, zigzag(-prev_lat));
                    varint(&mut lon_col, zigzag(-prev_lon));
                    prev_lat = 0;
                    prev_lon = 0;
                    density_col.push(0);
                    varint(&mut flags_col, 0);
                    encode_edge_list(&mut fallback_lists, &[], edge_ids);
                    encode_edge_list(&mut fallback_lists, &[], edge_ids);
                    continue;
                }
            };
            varint(&mut lat_col, zigzag(node.lat_e7 as i64 - prev_lat));
            varint(&mut lon_col, zigzag(node.lon_e7 as i64 - prev_lon));
            prev_lat = node.lat_e7 as i64;
            prev_lon = node.lon_e7 as i64;
            density_col.push(node.density);
            varint(&mut flags_col, node.flags as u64);
            turn_col.extend_from_slice(&node.turn_matrix);
            let idx = *node_map
                .get(&rec.key)
                .ok_or_else(|| FormatError::new("internal node map miss"))?
                as usize;
            let in_exp =
                &csr.in_edges[csr.in_offsets[idx] as usize..csr.in_offsets[idx + 1] as usize];
            let out_exp =
                &csr.out_edges[csr.out_offsets[idx] as usize..csr.out_offsets[idx + 1] as usize];
            let derived = list_matches(&node.incoming, in_exp, edge_map)
                && list_matches(&node.outgoing, out_exp, edge_map);
            if derived {
                set_bit(&mut derived_bits, i);
            } else {
                encode_edge_list(&mut fallback_lists, &node.incoming, edge_ids);
                encode_edge_list(&mut fallback_lists, &node.outgoing, edge_ids);
            }
        }
        emitter.emit(
            bucket as u16,
            count,
            vec![
                keys_col,
                lat_col,
                lon_col,
                density_col,
                flags_col,
                derived_bits,
                fallback_lists,
                turn_col,
                raw_fallback.finish(),
            ],
        )?;
    }
    Ok(())
}

fn encode_edge_chunks(
    records: &[&RawRecord],
    edge_buckets: &HashMap<u64, u16>,
    node_ids: &StableEncoder,
    name_ids: &StableEncoder,
    geom_ids: &StableEncoder,
    chunks: &mut Vec<Pack3Chunk>,
    seen: &mut HashSet<u64>,
) -> Result<(), FormatError> {
    let total = records.len() as u64;
    let mut emitter = SectionEmitter::new(chunks, seen, 3, total);
    if records.is_empty() {
        emitter.emit(0, 0, empty_columns(RecordKind::Edge))?;
        return Ok(());
    }
    for (bucket, rows) in group_records_by_map(records, edge_buckets, EDGE_BUCKET_BITS)
        .into_iter()
        .enumerate()
    {
        if rows.is_empty() {
            continue;
        }
        let count = rows.len();
        let mut key_bits = vec![0u8; bitset_len(count)];
        let mut key_exc = Vec::new();
        let mut from_bw = BitWriter::new();
        let mut from_esc = Vec::new();
        let mut to_bw = BitWriter::new();
        let mut to_esc = Vec::new();
        let mut geom_enc = StableRefEncoder::new(count);
        let mut name_enc = StableRefEncoder::new(count);
        let mut ref_enc = StableRefEncoder::new(count);
        let mut way_ids: Vec<u64> = Vec::with_capacity(count);
        let mut speed_col = Vec::new();
        let mut limit_col = Vec::with_capacity(count);
        let mut length_col = Vec::new();
        let mut grade_col = Vec::with_capacity(count);
        let mut class_col = Vec::with_capacity(count);
        let mut use_col = Vec::with_capacity(count);
        let mut surface_col = Vec::with_capacity(count);
        let mut density_col = Vec::with_capacity(count);
        let mut flags_col = Vec::new();
        let mut access_forward_col = Vec::new();
        let mut access_reverse_col = Vec::new();
        let mut llindex_col = Vec::new();
        let mut rev_bits = vec![0u8; bitset_len(count)];
        let mut fallback = RawFallbackWriter::new(count);
        for (i, rec) in rows.iter().enumerate() {
            let edge = match EdgeRecord::decode(rec.key, &rec.payload) {
                Ok(edge)
                    if edge.lane_count == 0
                        && edge.name_consistency == 0
                        && edge.names.is_empty() =>
                {
                    edge
                }
                _ => {
                    fallback.mark(i, &rec.payload);
                    write_forced_escape(&mut from_bw, &mut from_esc, 0, node_ids);
                    write_forced_escape(&mut to_bw, &mut to_esc, 0, node_ids);
                    geom_enc.push(i, 0, geom_ids);
                    name_enc.push(i, 0, name_ids);
                    ref_enc.push(i, 0, name_ids);
                    key_exc.extend_from_slice(&rec.key.to_le_bytes());
                    way_ids.push(0);
                    varint(&mut speed_col, 0);
                    limit_col.push(0);
                    varint(&mut length_col, 0);
                    grade_col.push(0);
                    class_col.push(0);
                    use_col.push(0);
                    surface_col.push(0);
                    density_col.push(0);
                    varint(&mut flags_col, 0);
                    varint(&mut access_forward_col, 0);
                    varint(&mut access_reverse_col, 0);
                    varint(&mut llindex_col, 0);
                    continue;
                }
            };
            let rev = edge.geom_reversed;
            write_stable_value(&mut from_bw, &mut from_esc, edge.from, node_ids);
            write_stable_value(&mut to_bw, &mut to_esc, edge.to, node_ids);
            geom_enc.push(i, edge.geom_key, geom_ids);
            name_enc.push(i, edge.name_key, name_ids);
            ref_enc.push(i, edge.ref_key, name_ids);
            if derive_edge_key(edge.way_id, edge.from, edge.to, rev) == rec.key {
                set_bit(&mut key_bits, i);
            } else {
                key_exc.extend_from_slice(&rec.key.to_le_bytes());
            }
            way_ids.push(edge.way_id);
            varint(&mut speed_col, edge.speed_kph as u64);
            limit_col.push(edge.speed_limit_kph);
            varint(&mut length_col, edge.length_m as u64);
            grade_col.push(edge.grade_index);
            class_col.push(edge.road_class);
            use_col.push(edge.use_type);
            surface_col.push(edge.surface);
            density_col.push(edge.density);
            varint(&mut flags_col, edge.flags as u64);
            varint(&mut access_forward_col, edge.access_forward as u64);
            varint(&mut access_reverse_col, edge.access_reverse as u64);
            varint(&mut llindex_col, edge.llindex as u64);
            if rev {
                set_bit(&mut rev_bits, i);
            }
        }
        let mut unique_ways = way_ids.clone();
        unique_ways.sort_unstable();
        unique_ways.dedup();
        let way_dict_col = encode_sorted_keys(&unique_ways)?;
        let way_width = if unique_ways.len() <= 1 {
            0
        } else {
            bits_needed((unique_ways.len() - 1) as u64)
        };
        let way_map: HashMap<u64, u32> = unique_ways
            .iter()
            .enumerate()
            .map(|(i, &k)| (k, i as u32))
            .collect();
        let mut way_bw = BitWriter::new();
        for way in &way_ids {
            let idx = *way_map
                .get(way)
                .ok_or_else(|| FormatError::new("internal way dictionary miss"))?;
            way_bw.write(idx as u64, way_width);
        }
        let way_idx_col = way_bw.finish();
        let (geom_mask, geom_values, geom_escapes) = geom_enc.finish();
        let (name_mask, name_values, name_escapes) = name_enc.finish();
        let (ref_mask, ref_values, ref_escapes) = ref_enc.finish();
        emitter.emit(
            bucket as u16,
            count,
            vec![
                key_bits,
                key_exc,
                from_bw.finish(),
                from_esc,
                to_bw.finish(),
                to_esc,
                geom_mask,
                geom_values,
                geom_escapes,
                name_mask,
                name_values,
                name_escapes,
                ref_mask,
                ref_values,
                ref_escapes,
                way_dict_col,
                way_idx_col,
                speed_col,
                limit_col,
                length_col,
                grade_col,
                class_col,
                use_col,
                surface_col,
                density_col,
                flags_col,
                access_forward_col,
                access_reverse_col,
                rev_bits,
                llindex_col,
                fallback.finish(),
            ],
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)] // pack3 geometry encoder needs all section context
fn encode_geom_chunks(
    records: &[&RawRecord],
    geom_buckets: &HashMap<u64, u16>,
    geom_ids: &StableEncoder,
    geom_first: &HashMap<GeomIdentity, (u32, u32, u8)>,
    node_lats: &[i32],
    node_lons: &[i32],
    chunks: &mut Vec<Pack3Chunk>,
    seen: &mut HashSet<u64>,
) -> Result<(), FormatError> {
    let total = records.len() as u64;
    let mut emitter = SectionEmitter::new(chunks, seen, 4, total);
    if records.is_empty() {
        emitter.emit(0, 0, empty_columns(RecordKind::Geometry))?;
        return Ok(());
    }
    for (bucket, rows) in group_records_by_map(records, geom_buckets, GEOM_BUCKET_BITS)
        .into_iter()
        .enumerate()
    {
        if rows.is_empty() {
            continue;
        }
        let count = rows.len();
        let mut counts_col = Vec::new();
        let mut derived_bits = vec![0u8; bitset_len(count)];
        let mut lat_col = Vec::new();
        let mut lon_col = Vec::new();
        let mut key_bits = vec![0u8; bitset_len(count)];
        let mut key_exc = Vec::new();
        let mut id_bw = BitWriter::new();
        let mut id_esc = Vec::new();
        let mut fallback = RawFallbackWriter::new(count);
        for (i, rec) in rows.iter().enumerate() {
            let identity = geom_identity(geom_ids, rec.key);
            write_stable_value(&mut id_bw, &mut id_esc, rec.key, geom_ids);
            let geom = match GeometryRecord::decode(&rec.payload) {
                Ok(geom) => geom,
                Err(_) => {
                    fallback.mark(i, &rec.payload);
                    varint(&mut counts_col, 0);
                    key_exc.extend_from_slice(&rec.key.to_le_bytes());
                    continue;
                }
            };
            let pc = geom.points.len();
            varint(&mut counts_col, pc as u64);
            let mut derived = false;
            if pc >= 2 {
                if let Some(&(fi, ti, rev)) = geom_first.get(&identity) {
                    let fi = fi as usize;
                    let ti = ti as usize;
                    if fi < node_lats.len() && ti < node_lats.len() {
                        let f = Point::new(node_lats[fi], node_lons[fi]);
                        let t = Point::new(node_lats[ti], node_lons[ti]);
                        let (start_pt, end_pt) = if rev != 0 { (t, f) } else { (f, t) };
                        if geom.points[0] == start_pt && geom.points[pc - 1] == end_pt {
                            derived = true;
                            set_bit(&mut derived_bits, i);
                            let mut prev_lat = start_pt.lat_e7 as i64;
                            let mut prev_lon = start_pt.lon_e7 as i64;
                            for point in &geom.points[1..pc - 1] {
                                varint(&mut lat_col, zigzag(point.lat_e7 as i64 - prev_lat));
                                varint(&mut lon_col, zigzag(point.lon_e7 as i64 - prev_lon));
                                prev_lat = point.lat_e7 as i64;
                                prev_lon = point.lon_e7 as i64;
                            }
                        }
                    }
                }
            }
            if !derived {
                if let Some(first) = geom.points.first() {
                    varint(&mut lat_col, zigzag(first.lat_e7 as i64));
                    varint(&mut lon_col, zigzag(first.lon_e7 as i64));
                    let mut prev_lat = first.lat_e7 as i64;
                    let mut prev_lon = first.lon_e7 as i64;
                    for point in &geom.points[1..] {
                        varint(&mut lat_col, zigzag(point.lat_e7 as i64 - prev_lat));
                        varint(&mut lon_col, zigzag(point.lon_e7 as i64 - prev_lon));
                        prev_lat = point.lat_e7 as i64;
                        prev_lon = point.lon_e7 as i64;
                    }
                }
            }
            let payload = geom.encode();
            if derive_content_key(b"geom", &payload) == rec.key {
                set_bit(&mut key_bits, i);
            } else {
                key_exc.extend_from_slice(&rec.key.to_le_bytes());
            }
        }
        emitter.emit(
            bucket as u16,
            count,
            vec![
                counts_col,
                derived_bits,
                lat_col,
                lon_col,
                key_bits,
                key_exc,
                id_bw.finish(),
                id_esc,
                fallback.finish(),
            ],
        )?;
    }
    Ok(())
}

fn encode_via_chunks(
    records: &[&RawRecord],
    edge_ids: &StableEncoder,
    chunks: &mut Vec<Pack3Chunk>,
    seen: &mut HashSet<u64>,
) -> Result<(), FormatError> {
    let total = records.len() as u64;
    let mut emitter = SectionEmitter::new(chunks, seen, 5, total);
    if records.is_empty() {
        emitter.emit(0, 0, empty_columns(RecordKind::ViaRestriction))?;
        return Ok(());
    }
    let keys: Vec<u64> = records.iter().map(|r| r.key).collect();
    let keys_col = encode_sorted_keys(&keys)?;
    let mut kinds_col = Vec::with_capacity(records.len());
    let mut lists_col = Vec::new();
    let mut fallback = RawFallbackWriter::new(records.len());
    for (i, rec) in records.iter().enumerate() {
        match ViaRestrictionRecord::decode(rec.key, &rec.payload) {
            Ok(via) => {
                kinds_col.push(via.kind);
                encode_edge_list(&mut lists_col, &via.from_edges, edge_ids);
                encode_edge_list(&mut lists_col, &via.via_edges, edge_ids);
                encode_edge_list(&mut lists_col, &via.to_edges, edge_ids);
            }
            Err(_) => {
                fallback.mark(i, &rec.payload);
                kinds_col.push(0);
                encode_edge_list(&mut lists_col, &[], edge_ids);
                encode_edge_list(&mut lists_col, &[], edge_ids);
                encode_edge_list(&mut lists_col, &[], edge_ids);
            }
        }
    }
    emitter.emit(
        0,
        records.len(),
        vec![keys_col, kinds_col, lists_col, fallback.finish()],
    )
}

fn encode_spatial_chunks(
    records: &[&RawRecord],
    edge_ids: &StableEncoder,
    chunks: &mut Vec<Pack3Chunk>,
    seen: &mut HashSet<u64>,
) -> Result<(), FormatError> {
    let total = records.len() as u64;
    let mut emitter = SectionEmitter::new(chunks, seen, 6, total);
    if records.is_empty() {
        emitter.emit(0, 0, empty_columns(RecordKind::Spatial))?;
        return Ok(());
    }
    let keys: Vec<u64> = records.iter().map(|r| r.key).collect();
    let keys_col = encode_sorted_keys(&keys)?;
    let mut lists_col = Vec::new();
    let mut fallback = RawFallbackWriter::new(records.len());
    for (i, rec) in records.iter().enumerate() {
        match SpatialRecord::decode(rec.key, &rec.payload) {
            Ok(spatial) => encode_edge_list(&mut lists_col, &spatial.edges, edge_ids),
            Err(_) => {
                fallback.mark(i, &rec.payload);
                encode_edge_list(&mut lists_col, &[], edge_ids);
            }
        }
    }
    emitter.emit(
        0,
        records.len(),
        vec![keys_col, lists_col, fallback.finish()],
    )
}

pub fn encode_pack3(records: &[RawRecord]) -> Result<EncodedPack3, FormatError> {
    let mut owned = records.to_vec();
    crate::pack::sort_records(&mut owned);
    let mut kind_records: Vec<Vec<&RawRecord>> = vec![Vec::new(); SECTION_COUNT];
    for rec in &owned {
        kind_records[rec.kind.index()].push(rec);
    }
    for group in &kind_records {
        if group.len() > MAX_RECORDS {
            return Err(FormatError::new("too many records in one section"));
        }
        for pair in group.windows(2) {
            if pair[1].key <= pair[0].key {
                return Err(FormatError::new(format!(
                    "duplicate record kind={} key={}",
                    pair[0].kind as u8, pair[0].key
                )));
            }
        }
    }
    let keys_of = |records: &[&RawRecord]| -> Vec<u64> { records.iter().map(|r| r.key).collect() };
    let name_keys = keys_of(&kind_records[0]);
    let node_keys = keys_of(&kind_records[1]);
    let edge_keys = keys_of(&kind_records[2]);
    let geom_keys = keys_of(&kind_records[3]);
    let name_ids = StableEncoder::new(&name_keys, NAME_ID_BITS);
    let node_ids = StableEncoder::new(&node_keys, NODE_ID_BITS);
    let edge_ids = StableEncoder::new(&edge_keys, EDGE_ID_BITS);
    let geom_ids = StableEncoder::new(&geom_keys, GEOM_ID_BITS);
    let node_map = make_map(&node_keys)?;
    let edge_map = make_map(&edge_keys)?;

    let mut node_lats = vec![0i32; node_keys.len()];
    let mut node_lons = vec![0i32; node_keys.len()];
    for (i, rec) in kind_records[1].iter().enumerate() {
        if let Ok(node) = NodeRecord::decode(rec.key, &rec.payload) {
            node_lats[i] = node.lat_e7;
            node_lons[i] = node.lon_e7;
        }
    }

    let edge_count = kind_records[2].len();
    if edge_count > u32::MAX as usize || node_keys.len() > u32::MAX as usize {
        return Err(FormatError::new("too many records for dense index"));
    }
    let node_buckets: HashMap<u64, u16> = node_keys
        .iter()
        .enumerate()
        .map(|(i, &key)| {
            (
                key,
                spatial_bucket(node_lats[i], node_lons[i], NODE_BUCKET_BITS),
            )
        })
        .collect();
    let mut geom_points: HashMap<u64, (i32, i32)> = HashMap::with_capacity(geom_keys.len());
    for rec in &kind_records[3] {
        if let Ok(geom) = GeometryRecord::decode(&rec.payload) {
            if !geom.points.is_empty() {
                let n = geom.points.len() as i64;
                let lat = geom.points.iter().map(|p| p.lat_e7 as i64).sum::<i64>() / n;
                let lon = geom.points.iter().map(|p| p.lon_e7 as i64).sum::<i64>() / n;
                geom_points.insert(rec.key, (lat as i32, lon as i32));
            }
        }
    }
    let geom_buckets: HashMap<u64, u16> = geom_keys
        .iter()
        .map(|&key| {
            let bucket = geom_points
                .get(&key)
                .map(|&(lat, lon)| spatial_bucket(lat, lon, GEOM_BUCKET_BITS))
                .unwrap_or_else(|| bucket_of_key(key, GEOM_BUCKET_BITS));
            (key, bucket)
        })
        .collect();
    let mut edge_buckets: HashMap<u64, u16> = HashMap::with_capacity(edge_count);
    let mut edge_from_idx = vec![NO_IDX; edge_count];
    let mut edge_to_idx = vec![NO_IDX; edge_count];
    let mut geom_first: HashMap<GeomIdentity, (u32, u32, u8)> = HashMap::new();
    for (i, rec) in kind_records[2].iter().enumerate() {
        let mut bucket = bucket_of_key(rec.key, EDGE_BUCKET_BITS);
        let edge = match EdgeRecord::decode(rec.key, &rec.payload) {
            Ok(edge) => edge,
            Err(_) => {
                edge_buckets.insert(rec.key, bucket);
                continue;
            }
        };
        let from = node_map.get(&edge.from).copied();
        let to = node_map.get(&edge.to).copied();
        if let (Some(fi), Some(ti)) = (from, to) {
            let lat = ((node_lats[fi as usize] as i64 + node_lats[ti as usize] as i64) / 2) as i32;
            let lon = ((node_lons[fi as usize] as i64 + node_lons[ti as usize] as i64) / 2) as i32;
            bucket = spatial_bucket(lat, lon, EDGE_BUCKET_BITS);
        }
        edge_buckets.insert(rec.key, bucket);
        if let Some(idx) = from {
            edge_from_idx[i] = idx;
        }
        if let Some(idx) = to {
            edge_to_idx[i] = idx;
        }
        if let (Some(fi), Some(ti)) = (from, to) {
            if geom_ids.contains(edge.geom_key) {
                let identity = geom_identity(&geom_ids, edge.geom_key);
                geom_first
                    .entry(identity)
                    .or_insert((fi, ti, u8::from(edge.geom_reversed)));
            }
        }
    }
    let csr = build_csr(node_keys.len(), edge_count, &edge_from_idx, &edge_to_idx);
    drop(edge_from_idx);
    drop(edge_to_idx);

    let mut chunks = Vec::new();
    let mut seen_ids = HashSet::new();
    encode_name_chunks(&kind_records[0], &mut chunks, &mut seen_ids)?;
    encode_node_chunks(
        &kind_records[1],
        &node_buckets,
        &node_map,
        &csr,
        &edge_map,
        &edge_ids,
        &mut chunks,
        &mut seen_ids,
    )?;
    encode_edge_chunks(
        &kind_records[2],
        &edge_buckets,
        &node_ids,
        &name_ids,
        &geom_ids,
        &mut chunks,
        &mut seen_ids,
    )?;
    encode_geom_chunks(
        &kind_records[3],
        &geom_buckets,
        &geom_ids,
        &geom_first,
        &node_lats,
        &node_lons,
        &mut chunks,
        &mut seen_ids,
    )?;
    encode_via_chunks(&kind_records[4], &edge_ids, &mut chunks, &mut seen_ids)?;
    encode_spatial_chunks(&kind_records[5], &edge_ids, &mut chunks, &mut seen_ids)?;
    chunks.sort_by_key(|c| (c.section, c.ordinal));

    let mut hasher = Sha256::new();
    let mut counts = RecordCounts::default();
    for rec in &owned {
        hasher.update([rec.kind as u8]);
        hasher.update(rec.key.to_le_bytes());
        let len = u32::try_from(rec.payload.len())
            .map_err(|_| FormatError::new("record payload too large"))?;
        hasher.update(len.to_le_bytes());
        hasher.update(&rec.payload);
        match rec.kind {
            RecordKind::Name => counts.name += 1,
            RecordKind::Node => counts.node += 1,
            RecordKind::Edge => counts.edge += 1,
            RecordKind::Geometry => counts.geometry += 1,
            RecordKind::ViaRestriction => counts.via_restriction += 1,
            RecordKind::Spatial => counts.spatial += 1,
        }
    }
    let root_hash: [u8; 32] = hasher.finalize().into();
    let file_sha256 = crate::pack::sha256(&serialize_pack3(&chunks)?);
    Ok(EncodedPack3 {
        chunks,
        summary: PackSummary {
            root_hash,
            file_sha256,
            counts,
        },
    })
}

// ---------------------------------------------------------------------------
// Decoder

struct Block {
    section: u8,
    bucket: u16,
    section_records: u64,
    count: usize,
    raw: Vec<u8>,
}

fn open_block<'a>(block: &'a Block) -> Result<ChunkHeader<'a>, FormatError> {
    let expected_cols = section_col_count(block.section)?;
    let hdr = parse_chunk_raw(&block.raw, block.section, expected_cols)?;
    if hdr.bucket != block.bucket
        || hdr.record_count != block.count
        || hdr.section_records != block.section_records
    {
        return Err(FormatError::new("pack3 chunk header mismatch"));
    }
    Ok(hdr)
}

fn decompress_blocks(chunks: &[Pack3Chunk]) -> Result<Vec<Vec<Block>>, FormatError> {
    validate_chunk_set(chunks)?;
    let mut grouped: Vec<Vec<&Pack3Chunk>> = vec![Vec::new(); SECTION_COUNT + 1];
    for chunk in chunks {
        grouped[chunk.section as usize].push(chunk);
    }
    let mut sections = Vec::with_capacity(SECTION_COUNT);
    for (section, group) in grouped.iter_mut().enumerate().skip(1) {
        if group.is_empty() {
            return Err(FormatError::new("pack3 section has no chunks"));
        }
        group.sort_by_key(|c| c.ordinal);
        let mut blocks = Vec::with_capacity(group.len());
        let mut expected_ordinal = 0u32;
        let mut total_count = 0u64;
        let mut prev_bucket: Option<u16> = None;
        for chunk in group.iter() {
            if chunk.ordinal != expected_ordinal {
                return Err(FormatError::new(
                    "pack3 section ordinals are not contiguous",
                ));
            }
            expected_ordinal = expected_ordinal
                .checked_add(1)
                .ok_or_else(|| FormatError::new("pack3 section has too many chunks"))?;
            let raw = zstd_decompress_exact(
                &chunk.bytes,
                chunk.raw_len as u64,
                MAX_CHUNK_RAW,
                "pack3 chunk",
            )?;
            let cols = section_col_count(section as u8)?;
            let hdr = parse_chunk_raw(&raw, section as u8, cols)?;
            if let Some(prev) = prev_bucket {
                if hdr.bucket <= prev {
                    return Err(FormatError::new("pack3 section buckets are not increasing"));
                }
            }
            prev_bucket = Some(hdr.bucket);
            total_count = total_count
                .checked_add(hdr.record_count as u64)
                .ok_or_else(|| FormatError::new("pack3 section record count overflow"))?;
            if total_count > MAX_RECORDS as u64 {
                return Err(FormatError::new(
                    "pack3 section record count is unreasonable",
                ));
            }
            blocks.push(Block {
                section: section as u8,
                bucket: hdr.bucket,
                section_records: hdr.section_records,
                count: hdr.record_count,
                raw,
            });
        }
        if blocks.is_empty() {
            return Err(FormatError::new("pack3 section has no chunks"));
        }
        sections.push(blocks);
    }
    Ok(sections)
}

fn decode_names(blocks: &[Block]) -> Result<(Vec<RawRecord>, Vec<u64>), FormatError> {
    let mut records = Vec::new();
    for block in blocks {
        let hdr = open_block(block)?;
        let cols = &hdr.columns;
        let count = hdr.record_count;
        if cols[NAME_STATE].len() != bitpack_len(count, 2)? {
            return Err(FormatError::new("name key state column length mismatch"));
        }
        if count > cols[NAME_LENS].len() {
            return Err(FormatError::new("name length column shorter than count"));
        }
        let mut states = BitReader::new(cols[NAME_STATE]);
        let mut exceptions = Cursor::new(cols[NAME_EXC]);
        let mut lens = Cursor::new(cols[NAME_LENS]);
        let mut text = Cursor::new(cols[NAME_TEXT]);
        let mut raw_fallback = RawFallbackReader::new(cols[NAME_FALLBACK], count)?;
        let mut prev: Option<u64> = None;
        for i in 0..count {
            let raw_fb = raw_fallback.is_fallback(i);
            let state = states.read(2)?;
            if state > 2 {
                return Err(FormatError::new("invalid name key state"));
            }
            let len_u64 = lens.var_u64()?;
            let len =
                usize::try_from(len_u64).map_err(|_| FormatError::new("name length too large"))?;
            let bytes = text.take(len)?;
            let text_str = std::str::from_utf8(bytes)
                .map_err(|_| FormatError::new("invalid UTF-8 name"))?
                .to_string();
            let key = match state {
                0 => exceptions.u64()?,
                1 => derive_content_key(b"name", bytes),
                _ => derive_content_key(b"ref", bytes),
            };
            if let Some(p) = prev {
                if key <= p {
                    return Err(FormatError::new("unsorted or duplicate name key"));
                }
            }
            prev = Some(key);
            if bucket_of_key(key, NAME_BUCKET_BITS) != block.bucket {
                return Err(FormatError::new("name key bucket mismatch"));
            }
            let payload = if raw_fb {
                raw_fallback.next_payload()?
            } else {
                NameRecord { text: text_str }.encode()
            };
            records.push(RawRecord::new(RecordKind::Name, key, payload));
        }
        raw_fallback.finish()?;
        exceptions.finish()?;
        lens.finish()?;
        text.finish()?;
    }
    records.sort_by_key(|r| r.key);
    for pair in records.windows(2) {
        if pair[1].key <= pair[0].key {
            return Err(FormatError::new("unsorted or duplicate name key"));
        }
    }
    let keys = records.iter().map(|r| r.key).collect();
    Ok((records, keys))
}

type NodeScalars = (Vec<u64>, Vec<i32>, Vec<i32>, HashMap<u64, u32>);
type EdgePass1 = (Vec<u64>, Csr, HashMap<GeomIdentity, (u32, u32, u8)>);

fn decode_node_scalars(blocks: &[Block]) -> Result<NodeScalars, FormatError> {
    let mut rows: Vec<(u64, i32, i32)> = Vec::new();
    for block in blocks {
        let hdr = open_block(block)?;
        let cols = &hdr.columns;
        let count = hdr.record_count;
        let keys = decode_sorted_keys(cols[NODE_KEYS], count)?;
        if cols[NODE_LAT].len() < count || cols[NODE_LON].len() < count {
            return Err(FormatError::new("node coordinate column too short"));
        }
        let mut lat_cur = Cursor::new(cols[NODE_LAT]);
        let mut lon_cur = Cursor::new(cols[NODE_LON]);
        let mut prev_lat = 0i64;
        let mut prev_lon = 0i64;
        for key in keys {
            let dlat = unzigzag(lat_cur.var_u64()?);
            let dlon = unzigzag(lon_cur.var_u64()?);
            let lat = prev_lat
                .checked_add(dlat)
                .ok_or_else(|| FormatError::new("node latitude overflow"))?;
            let lon = prev_lon
                .checked_add(dlon)
                .ok_or_else(|| FormatError::new("node longitude overflow"))?;
            if lat < i32::MIN as i64
                || lat > i32::MAX as i64
                || lon < i32::MIN as i64
                || lon > i32::MAX as i64
            {
                return Err(FormatError::new("node coordinate out of range"));
            }
            prev_lat = lat;
            prev_lon = lon;
            rows.push((key, lat as i32, lon as i32));
        }
        lat_cur.finish()?;
        lon_cur.finish()?;
        if cols[NODE_DENSITY].len() != count {
            return Err(FormatError::new("node density column length mismatch"));
        }
        validate_bitset(cols[NODE_DERIVED], count)?;
        if count > cols[NODE_FLAGS].len() {
            return Err(FormatError::new("node flags column too short"));
        }
        let mut flags_cur = Cursor::new(cols[NODE_FLAGS]);
        for _ in 0..count {
            flags_cur.var_u64()?;
        }
        flags_cur.finish()?;
        let _ = RawFallbackReader::new(cols[NODE_FALLBACK], count)?;
    }
    rows.sort_by_key(|row| row.0);
    for pair in rows.windows(2) {
        if pair[1].0 <= pair[0].0 {
            return Err(FormatError::new("duplicate node key"));
        }
    }
    let mut keys = Vec::with_capacity(rows.len());
    let mut lats = Vec::with_capacity(rows.len());
    let mut lons = Vec::with_capacity(rows.len());
    for (key, lat, lon) in rows {
        keys.push(key);
        lats.push(lat);
        lons.push(lon);
    }
    let map = make_map(&keys)?;
    Ok((keys, lats, lons, map))
}

struct GeomIds {
    ids: HashSet<u32>,
    escapes: HashSet<u64>,
}

fn collect_geom_ids(blocks: &[Block]) -> Result<GeomIds, FormatError> {
    let mut ids = HashSet::new();
    let mut escapes = HashSet::new();
    let sentinel = stable_sentinel(GEOM_ID_BITS);
    for block in blocks {
        let hdr = open_block(block)?;
        let cols = &hdr.columns;
        let count = hdr.record_count;
        if cols[GEOM_ID_VALUES].len() != bitpack_len(count, GEOM_ID_BITS)? {
            return Err(FormatError::new("geometry id column length mismatch"));
        }
        let mut bw = BitReader::new(cols[GEOM_ID_VALUES]);
        let mut esc = Cursor::new(cols[GEOM_ID_ESCAPES]);
        for _ in 0..count {
            let value = bw.read(GEOM_ID_BITS)? as u32;
            if value == sentinel {
                let key = esc.u64()?;
                if !escapes.insert(key) {
                    return Err(FormatError::new("duplicate geometry escaped id"));
                }
            } else if !ids.insert(value) {
                return Err(FormatError::new("duplicate geometry id"));
            }
        }
        esc.finish()?;
    }
    Ok(GeomIds { ids, escapes })
}

struct EdgePass1Row {
    key: u64,
    from_idx: u32,
    to_idx: u32,
    rev: bool,
    geom: Option<GeomIdentity>,
}

fn decode_edges_pass1(
    blocks: &[Block],
    node_keys: &[u64],
    node_map: &HashMap<u64, u32>,
    node_resolver: &StableResolver,
    geom_ids: &GeomIds,
) -> Result<EdgePass1, FormatError> {
    let mut rows: Vec<EdgePass1Row> = Vec::new();
    let geom_sentinel = stable_sentinel(GEOM_ID_BITS);
    for block in blocks {
        let hdr = open_block(block)?;
        let cols = &hdr.columns;
        let count = hdr.record_count;
        let has_llindex = hdr.version >= PACK3_VERSION;
        let fallback_col = if has_llindex {
            cols[EDGE_FALLBACK]
        } else {
            cols[EDGE_PRE_LLINDEX_FALLBACK]
        };
        validate_bitset(cols[EDGE_KEY_DERIVED], count)?;
        validate_bitset(cols[EDGE_GEOM_MASK], count)?;
        validate_bitset(cols[EDGE_NAME_MASK], count)?;
        validate_bitset(cols[EDGE_REF_MASK], count)?;
        validate_bitset(cols[EDGE_REVERSED], count)?;
        if cols[EDGE_FROM].len() != bitpack_len(count, NODE_ID_BITS)? {
            return Err(FormatError::new("dense reference column length mismatch"));
        }
        if cols[EDGE_TO].len() != bitpack_len(count, NODE_ID_BITS)? {
            return Err(FormatError::new("dense reference column length mismatch"));
        }
        if cols[EDGE_GEOM].len() != bitpack_len(popcount(cols[EDGE_GEOM_MASK]), GEOM_ID_BITS)? {
            return Err(FormatError::new("sparse reference column length mismatch"));
        }
        if cols[EDGE_NAME].len() != bitpack_len(popcount(cols[EDGE_NAME_MASK]), NAME_ID_BITS)? {
            return Err(FormatError::new("sparse reference column length mismatch"));
        }
        if cols[EDGE_REF].len() != bitpack_len(popcount(cols[EDGE_REF_MASK]), NAME_ID_BITS)? {
            return Err(FormatError::new("sparse reference column length mismatch"));
        }
        for col in [
            EDGE_LIMIT,
            EDGE_GRADE,
            EDGE_CLASS,
            EDGE_USE,
            EDGE_SURFACE,
            EDGE_DENSITY,
        ] {
            if cols[col].len() != count {
                return Err(FormatError::new("edge attribute column length mismatch"));
            }
        }
        let way_ids = decode_way_ids(cols[EDGE_WAY_DICT])?;
        let way_width = if way_ids.len() <= 1 {
            0
        } else {
            bits_needed((way_ids.len() - 1) as u64)
        };
        if cols[EDGE_WAY_INDEX].len() != bitpack_len(count, way_width)? {
            return Err(FormatError::new("way index column length mismatch"));
        }
        let mut from_bw = BitReader::new(cols[EDGE_FROM]);
        let mut from_esc = Cursor::new(cols[EDGE_FROM_ESC]);
        let mut to_bw = BitReader::new(cols[EDGE_TO]);
        let mut to_esc = Cursor::new(cols[EDGE_TO_ESC]);
        let mut geom_reader = SparseStableReader::new(
            cols[EDGE_GEOM_MASK],
            cols[EDGE_GEOM],
            cols[EDGE_GEOM_ESC],
            count,
            GEOM_ID_BITS,
        )?;
        let mut way_reader = BitReader::new(cols[EDGE_WAY_INDEX]);
        let mut key_exc = Cursor::new(cols[EDGE_KEY_EXCEPTIONS]);
        let raw_fallback = RawFallbackReader::new(fallback_col, count)?;
        let mut prev_key: Option<u64> = None;
        for i in 0..count {
            let from_key = resolve_required_ref(&mut from_bw, &mut from_esc, node_resolver)?;
            let to_key = resolve_required_ref(&mut to_bw, &mut to_esc, node_resolver)?;
            let geom = match geom_reader.next_raw()? {
                None => None,
                Some(RawRef::Id(value)) => Some(GeomIdentity::Id(value)),
                Some(RawRef::Escaped(key)) => Some(GeomIdentity::Key(key)),
            };
            let way_index = way_reader.read(way_width)? as usize;
            if way_index >= way_ids.len() {
                return Err(FormatError::new("way index out of range"));
            }
            let way_id = way_ids[way_index];
            let rev = get_bit(cols[EDGE_REVERSED], i);
            let key = if get_bit(cols[EDGE_KEY_DERIVED], i) {
                derive_edge_key(way_id, from_key, to_key, rev)
            } else {
                key_exc.u64()?
            };
            if let Some(prev) = prev_key {
                if key <= prev {
                    return Err(FormatError::new("unsorted or duplicate edge key"));
                }
            }
            prev_key = Some(key);
            let raw_fb = raw_fallback.is_fallback(i);
            let (from_idx, to_idx) = if raw_fb {
                (NO_IDX, NO_IDX)
            } else {
                (
                    node_map.get(&from_key).copied().unwrap_or(NO_IDX),
                    node_map.get(&to_key).copied().unwrap_or(NO_IDX),
                )
            };
            rows.push(EdgePass1Row {
                key,
                from_idx,
                to_idx,
                rev,
                geom,
            });
        }
        from_esc.finish()?;
        to_esc.finish()?;
        geom_reader.finish()?;
        key_exc.finish()?;
        let _ = geom_sentinel;
    }
    rows.sort_by_key(|row| row.key);
    for pair in rows.windows(2) {
        if pair[1].key <= pair[0].key {
            return Err(FormatError::new("unsorted or duplicate edge key"));
        }
    }
    let edge_keys: Vec<u64> = rows.iter().map(|row| row.key).collect();
    let from_idx: Vec<u32> = rows.iter().map(|row| row.from_idx).collect();
    let to_idx: Vec<u32> = rows.iter().map(|row| row.to_idx).collect();
    let csr = build_csr(node_keys.len(), rows.len(), &from_idx, &to_idx);
    let mut first: HashMap<GeomIdentity, (u32, u32, u8)> = HashMap::new();
    for row in &rows {
        let Some(identity) = row.geom else {
            continue;
        };
        if row.from_idx == NO_IDX || row.to_idx == NO_IDX {
            continue;
        }
        let exists = match identity {
            GeomIdentity::Id(value) => geom_ids.ids.contains(&value),
            GeomIdentity::Key(key) => geom_ids.escapes.contains(&key),
        };
        if exists {
            first
                .entry(identity)
                .or_insert((row.from_idx, row.to_idx, u8::from(row.rev)));
        }
    }
    Ok((edge_keys, csr, first))
}

fn decode_geometry(
    blocks: &[Block],
    node_lats: &[i32],
    node_lons: &[i32],
    first: &HashMap<GeomIdentity, (u32, u32, u8)>,
) -> Result<(Vec<RawRecord>, Vec<u64>), FormatError> {
    let mut temp: Vec<(RawRecord, GeomIdentity)> = Vec::new();
    let sentinel = stable_sentinel(GEOM_ID_BITS);
    for block in blocks {
        let hdr = open_block(block)?;
        let cols = &hdr.columns;
        let count = hdr.record_count;
        validate_bitset(cols[GEOM_DERIVED], count)?;
        validate_bitset(cols[GEOM_KEY_BITS], count)?;
        if cols[GEOM_ID_VALUES].len() != bitpack_len(count, GEOM_ID_BITS)? {
            return Err(FormatError::new("geometry id column length mismatch"));
        }
        if count > cols[GEOM_COUNTS].len() {
            return Err(FormatError::new(
                "geometry count column shorter than records",
            ));
        }
        let mut counts_cur = Cursor::new(cols[GEOM_COUNTS]);
        let mut lat_cur = Cursor::new(cols[GEOM_LAT]);
        let mut lon_cur = Cursor::new(cols[GEOM_LON]);
        let mut key_exc = Cursor::new(cols[GEOM_KEY_EXC]);
        let mut id_bw = BitReader::new(cols[GEOM_ID_VALUES]);
        let mut id_esc = Cursor::new(cols[GEOM_ID_ESCAPES]);
        let mut raw_fallback = RawFallbackReader::new(cols[GEOM_FALLBACK], count)?;
        let lat_len = cols[GEOM_LAT].len();
        let lon_len = cols[GEOM_LON].len();
        let mut prev_key: Option<u64> = None;
        for i in 0..count {
            let raw_fb = raw_fallback.is_fallback(i);
            let id_value = id_bw.read(GEOM_ID_BITS)? as u32;
            let identity = if id_value == sentinel {
                GeomIdentity::Key(id_esc.u64()?)
            } else {
                GeomIdentity::Id(id_value)
            };
            let pc_u64 = counts_cur.var_u64()?;
            let pc = usize::try_from(pc_u64)
                .map_err(|_| FormatError::new("geometry point count too large"))?;
            if pc > lat_len.saturating_add(2) || pc > lon_len.saturating_add(2) {
                return Err(FormatError::new("geometry point count exceeds payload"));
            }
            let derived = get_bit(cols[GEOM_DERIVED], i);
            let mut points = Vec::with_capacity(pc.min(4096));
            if derived {
                if pc < 2 {
                    return Err(FormatError::new("derived geometry has too few points"));
                }
                let (fi, ti, rev) = first
                    .get(&identity)
                    .copied()
                    .ok_or_else(|| FormatError::new("derived geometry has no edge endpoint"))?;
                if fi as usize >= node_lats.len() || ti as usize >= node_lats.len() {
                    return Err(FormatError::new("derived geometry node out of range"));
                }
                let f = Point::new(node_lats[fi as usize], node_lons[fi as usize]);
                let t = Point::new(node_lats[ti as usize], node_lons[ti as usize]);
                let (start_pt, end_pt) = if rev != 0 { (t, f) } else { (f, t) };
                points.push(start_pt);
                let mut prev_lat = start_pt.lat_e7 as i64;
                let mut prev_lon = start_pt.lon_e7 as i64;
                for _ in 1..pc - 1 {
                    let lat = prev_lat
                        .checked_add(unzigzag(lat_cur.var_u64()?))
                        .ok_or_else(|| FormatError::new("geometry latitude overflow"))?;
                    let lon = prev_lon
                        .checked_add(unzigzag(lon_cur.var_u64()?))
                        .ok_or_else(|| FormatError::new("geometry longitude overflow"))?;
                    if lat < i32::MIN as i64
                        || lat > i32::MAX as i64
                        || lon < i32::MIN as i64
                        || lon > i32::MAX as i64
                    {
                        return Err(FormatError::new("geometry coordinate out of range"));
                    }
                    prev_lat = lat;
                    prev_lon = lon;
                    points.push(Point::new(lat as i32, lon as i32));
                }
                points.push(end_pt);
            } else if pc > 0 {
                let mut prev_lat = 0i64;
                let mut prev_lon = 0i64;
                for _ in 0..pc {
                    let lat = prev_lat
                        .checked_add(unzigzag(lat_cur.var_u64()?))
                        .ok_or_else(|| FormatError::new("geometry latitude overflow"))?;
                    let lon = prev_lon
                        .checked_add(unzigzag(lon_cur.var_u64()?))
                        .ok_or_else(|| FormatError::new("geometry longitude overflow"))?;
                    if lat < i32::MIN as i64
                        || lat > i32::MAX as i64
                        || lon < i32::MIN as i64
                        || lon > i32::MAX as i64
                    {
                        return Err(FormatError::new("geometry coordinate out of range"));
                    }
                    prev_lat = lat;
                    prev_lon = lon;
                    points.push(Point::new(lat as i32, lon as i32));
                }
            }
            let geom = GeometryRecord { points };
            let mut payload = geom.encode();
            let key_bits = get_bit(cols[GEOM_KEY_BITS], i);
            let mut key = if key_bits { 0 } else { key_exc.u64()? };
            if raw_fb {
                payload = raw_fallback.next_payload()?;
            }
            if key_bits {
                key = derive_content_key(b"geom", &payload);
            }
            if let Some(prev) = prev_key {
                if key <= prev {
                    return Err(FormatError::new("unsorted or duplicate geometry key"));
                }
            }
            prev_key = Some(key);
            temp.push((RawRecord::new(RecordKind::Geometry, key, payload), identity));
        }
        counts_cur.finish()?;
        lat_cur.finish()?;
        lon_cur.finish()?;
        key_exc.finish()?;
        id_esc.finish()?;
        raw_fallback.finish()?;
    }
    let keys: Vec<u64> = temp.iter().map(|(rec, _)| rec.key).collect();
    let ids = StableEncoder::new(&keys, GEOM_ID_BITS);
    for (rec, identity) in &temp {
        if geom_identity(&ids, rec.key) != *identity {
            return Err(FormatError::new("geometry stable id mismatch"));
        }
    }
    temp.sort_by_key(|(rec, _)| rec.key);
    for pair in temp.windows(2) {
        if pair[1].0.key <= pair[0].0.key {
            return Err(FormatError::new("unsorted or duplicate geometry key"));
        }
    }
    let records: Vec<RawRecord> = temp.into_iter().map(|(rec, _)| rec).collect();
    let keys = records.iter().map(|r| r.key).collect();
    Ok((records, keys))
}

fn decode_edges_pass2(
    blocks: &[Block],
    node_resolver: &StableResolver,
    name_resolver: &StableResolver,
    geom_resolver: &StableResolver,
    expected_keys: &[u64],
) -> Result<Vec<RawRecord>, FormatError> {
    let mut records = Vec::with_capacity(expected_keys.len().min(1_000_000));
    for block in blocks {
        let hdr = open_block(block)?;
        let cols = &hdr.columns;
        let count = hdr.record_count;
        let has_llindex = hdr.version >= PACK3_VERSION;
        let fallback_col = if has_llindex {
            cols[EDGE_FALLBACK]
        } else {
            cols[EDGE_PRE_LLINDEX_FALLBACK]
        };
        validate_bitset(cols[EDGE_KEY_DERIVED], count)?;
        validate_bitset(cols[EDGE_GEOM_MASK], count)?;
        validate_bitset(cols[EDGE_NAME_MASK], count)?;
        validate_bitset(cols[EDGE_REF_MASK], count)?;
        validate_bitset(cols[EDGE_REVERSED], count)?;
        if cols[EDGE_FROM].len() != bitpack_len(count, NODE_ID_BITS)?
            || cols[EDGE_TO].len() != bitpack_len(count, NODE_ID_BITS)?
        {
            return Err(FormatError::new("dense reference column length mismatch"));
        }
        if cols[EDGE_GEOM].len() != bitpack_len(popcount(cols[EDGE_GEOM_MASK]), GEOM_ID_BITS)?
            || cols[EDGE_NAME].len() != bitpack_len(popcount(cols[EDGE_NAME_MASK]), NAME_ID_BITS)?
            || cols[EDGE_REF].len() != bitpack_len(popcount(cols[EDGE_REF_MASK]), NAME_ID_BITS)?
        {
            return Err(FormatError::new("sparse reference column length mismatch"));
        }
        for col in [
            EDGE_LIMIT,
            EDGE_GRADE,
            EDGE_CLASS,
            EDGE_USE,
            EDGE_SURFACE,
            EDGE_DENSITY,
        ] {
            if cols[col].len() != count {
                return Err(FormatError::new("edge attribute column length mismatch"));
            }
        }
        if count > cols[EDGE_SPEED].len()
            || count > cols[EDGE_LENGTH].len()
            || count > cols[EDGE_FLAGS].len()
        {
            return Err(FormatError::new("edge varint column shorter than count"));
        }
        let way_ids = decode_way_ids(cols[EDGE_WAY_DICT])?;
        let way_width = if way_ids.len() <= 1 {
            0
        } else {
            bits_needed((way_ids.len() - 1) as u64)
        };
        if cols[EDGE_WAY_INDEX].len() != bitpack_len(count, way_width)? {
            return Err(FormatError::new("way index column length mismatch"));
        }
        let mut from_bw = BitReader::new(cols[EDGE_FROM]);
        let mut from_esc = Cursor::new(cols[EDGE_FROM_ESC]);
        let mut to_bw = BitReader::new(cols[EDGE_TO]);
        let mut to_esc = Cursor::new(cols[EDGE_TO_ESC]);
        let mut geom_reader = SparseStableReader::new(
            cols[EDGE_GEOM_MASK],
            cols[EDGE_GEOM],
            cols[EDGE_GEOM_ESC],
            count,
            GEOM_ID_BITS,
        )?;
        let mut name_reader = SparseStableReader::new(
            cols[EDGE_NAME_MASK],
            cols[EDGE_NAME],
            cols[EDGE_NAME_ESC],
            count,
            NAME_ID_BITS,
        )?;
        let mut ref_reader = SparseStableReader::new(
            cols[EDGE_REF_MASK],
            cols[EDGE_REF],
            cols[EDGE_REF_ESC],
            count,
            NAME_ID_BITS,
        )?;
        let mut way_reader = BitReader::new(cols[EDGE_WAY_INDEX]);
        let mut key_exc = Cursor::new(cols[EDGE_KEY_EXCEPTIONS]);
        let mut speed_cur = Cursor::new(cols[EDGE_SPEED]);
        let mut length_cur = Cursor::new(cols[EDGE_LENGTH]);
        let mut flags_cur = Cursor::new(cols[EDGE_FLAGS]);
        let mut access_forward_cur = Cursor::new(cols[EDGE_ACCESS_FORWARD]);
        let mut access_reverse_cur = Cursor::new(cols[EDGE_ACCESS_REVERSE]);
        let mut llindex_cur = Cursor::new(if has_llindex { cols[EDGE_LLINDEX] } else { &[] });
        let mut raw_fallback = RawFallbackReader::new(fallback_col, count)?;
        for i in 0..count {
            let from_key = resolve_required_ref(&mut from_bw, &mut from_esc, node_resolver)?;
            let to_key = resolve_required_ref(&mut to_bw, &mut to_esc, node_resolver)?;
            let geom_key = match geom_reader.next_raw()? {
                None => 0,
                Some(raw) => resolve_sparse_ref(raw, geom_resolver)?,
            };
            let name_key = match name_reader.next_raw()? {
                None => 0,
                Some(raw) => resolve_sparse_ref(raw, name_resolver)?,
            };
            let ref_key = match ref_reader.next_raw()? {
                None => 0,
                Some(raw) => resolve_sparse_ref(raw, name_resolver)?,
            };
            let way_index = way_reader.read(way_width)? as usize;
            if way_index >= way_ids.len() {
                return Err(FormatError::new("way index out of range"));
            }
            let way_id = way_ids[way_index];
            let rev = get_bit(cols[EDGE_REVERSED], i);
            let key = if get_bit(cols[EDGE_KEY_DERIVED], i) {
                derive_edge_key(way_id, from_key, to_key, rev)
            } else {
                key_exc.u64()?
            };
            let speed_kph = u16::try_from(speed_cur.var_u64()?)
                .map_err(|_| FormatError::new("edge speed out of range"))?;
            let length_m = u32::try_from(length_cur.var_u64()?)
                .map_err(|_| FormatError::new("edge length out of range"))?;
            let flags = u32::try_from(flags_cur.var_u64()?)
                .map_err(|_| FormatError::new("edge flags out of range"))?;
            let access_forward = u16::try_from(access_forward_cur.var_u64()?)
                .map_err(|_| FormatError::new("edge access_forward out of range"))?;
            let access_reverse = u16::try_from(access_reverse_cur.var_u64()?)
                .map_err(|_| FormatError::new("edge access_reverse out of range"))?;
            let llindex = if has_llindex {
                u32::try_from(llindex_cur.var_u64()?)
                    .map_err(|_| FormatError::new("edge llindex out of range"))?
            } else {
                0
            };
            let raw_fb = raw_fallback.is_fallback(i);
            let edge = EdgeRecord {
                key,
                from: from_key,
                to: to_key,
                way_id,
                llindex,
                name_key,
                ref_key,
                names: Vec::new(),
                lane_count: 0,
                name_consistency: 0,
                geom_key,
                speed_kph,
                speed_limit_kph: cols[EDGE_LIMIT][i],
                length_m,
                grade_index: cols[EDGE_GRADE][i],
                road_class: cols[EDGE_CLASS][i],
                use_type: cols[EDGE_USE][i],
                surface: cols[EDGE_SURFACE][i],
                density: cols[EDGE_DENSITY][i],
                flags,
                access_forward,
                access_reverse,
                geom_reversed: rev,
            };
            let payload = if raw_fb {
                raw_fallback.next_payload()?
            } else {
                edge.encode()
            };
            records.push(RawRecord::new(RecordKind::Edge, key, payload));
        }
        from_esc.finish()?;
        to_esc.finish()?;
        geom_reader.finish()?;
        name_reader.finish()?;
        ref_reader.finish()?;
        key_exc.finish()?;
        speed_cur.finish()?;
        length_cur.finish()?;
        flags_cur.finish()?;
        access_forward_cur.finish()?;
        access_reverse_cur.finish()?;
        if has_llindex {
            llindex_cur.finish()?;
        }
        raw_fallback.finish()?;
    }
    records.sort_by_key(|r| r.key);
    if records.len() != expected_keys.len() {
        return Err(FormatError::new("edge record count mismatch"));
    }
    for (rec, expected) in records.iter().zip(expected_keys.iter()) {
        if rec.key != *expected {
            return Err(FormatError::new("edge key mismatch between passes"));
        }
    }
    Ok(records)
}

#[allow(clippy::too_many_arguments)] // pack3 node decoder needs all section context
fn decode_node_payloads(
    blocks: &[Block],
    expected_keys: &[u64],
    node_map: &HashMap<u64, u32>,
    node_lats: &[i32],
    node_lons: &[i32],
    csr: &Csr,
    edge_keys: &[u64],
    edge_resolver: &StableResolver,
) -> Result<Vec<RawRecord>, FormatError> {
    let mut records = Vec::with_capacity(expected_keys.len().min(1_000_000));
    for block in blocks {
        let hdr = open_block(block)?;
        let cols = &hdr.columns;
        let count = hdr.record_count;
        let keys = decode_sorted_keys(cols[NODE_KEYS], count)?;
        if cols[NODE_DENSITY].len() != count {
            return Err(FormatError::new("node density column length mismatch"));
        }
        validate_bitset(cols[NODE_DERIVED], count)?;
        if count > cols[NODE_FLAGS].len() {
            return Err(FormatError::new("node flags column too short"));
        }
        let mut flags_cur = Cursor::new(cols[NODE_FLAGS]);
        let mut fallback_lists = Cursor::new(cols[NODE_FALLBACK_LISTS]);
        let mut turns = Cursor::new(cols[NODE_TURNS]);
        let mut raw_fallback = RawFallbackReader::new(cols[NODE_FALLBACK], count)?;
        for i in 0..count {
            let key = keys[i];
            let idx = *node_map
                .get(&key)
                .ok_or_else(|| FormatError::new("node key missing from scalar pass"))?
                as usize;
            let flags = u32::try_from(flags_cur.var_u64()?)
                .map_err(|_| FormatError::new("node flags out of range"))?;
            let derived = get_bit(cols[NODE_DERIVED], i);
            let (incoming, outgoing) = if derived {
                let in_start = csr.in_offsets[idx] as usize;
                let in_end = csr.in_offsets[idx + 1] as usize;
                let out_start = csr.out_offsets[idx] as usize;
                let out_end = csr.out_offsets[idx + 1] as usize;
                if in_end > csr.in_edges.len() || out_end > csr.out_edges.len() {
                    return Err(FormatError::new("node adjacency index out of range"));
                }
                let mut inc = Vec::with_capacity((in_end - in_start).min(1024));
                for &ei in &csr.in_edges[in_start..in_end] {
                    inc.push(
                        *edge_keys
                            .get(ei as usize)
                            .ok_or_else(|| FormatError::new("edge index out of range"))?,
                    );
                }
                let mut out = Vec::with_capacity((out_end - out_start).min(1024));
                for &ei in &csr.out_edges[out_start..out_end] {
                    out.push(
                        *edge_keys
                            .get(ei as usize)
                            .ok_or_else(|| FormatError::new("edge index out of range"))?,
                    );
                }
                (inc, out)
            } else {
                (
                    decode_edge_list(&mut fallback_lists, edge_resolver)?,
                    decode_edge_list(&mut fallback_lists, edge_resolver)?,
                )
            };
            let turn_len = incoming
                .len()
                .checked_mul(outgoing.len())
                .and_then(|n| n.checked_mul(2))
                .ok_or_else(|| FormatError::new("node turn matrix length overflow"))?;
            let turn_matrix = turns.take(turn_len)?.to_vec();
            let raw_fb = raw_fallback.is_fallback(i);
            let node = NodeRecord {
                key,
                lat_e7: node_lats[idx],
                lon_e7: node_lons[idx],
                density: cols[NODE_DENSITY][i],
                flags,
                incoming,
                outgoing,
                turn_matrix,
            };
            let payload = if raw_fb {
                raw_fallback.next_payload()?
            } else {
                node.encode()
            };
            records.push(RawRecord::new(RecordKind::Node, key, payload));
        }
        flags_cur.finish()?;
        fallback_lists.finish()?;
        turns.finish()?;
        raw_fallback.finish()?;
    }
    records.sort_by_key(|r| r.key);
    if records.len() != expected_keys.len() {
        return Err(FormatError::new("node record count mismatch"));
    }
    for (rec, expected) in records.iter().zip(expected_keys.iter()) {
        if rec.key != *expected {
            return Err(FormatError::new("node key mismatch between passes"));
        }
    }
    Ok(records)
}

fn decode_via(
    blocks: &[Block],
    edge_resolver: &StableResolver,
) -> Result<Vec<RawRecord>, FormatError> {
    let mut records = Vec::new();
    for block in blocks {
        let hdr = open_block(block)?;
        let cols = &hdr.columns;
        let count = hdr.record_count;
        let keys = decode_sorted_keys(cols[VIA_KEYS], count)?;
        if cols[VIA_KINDS].len() != count {
            return Err(FormatError::new("via kind column length mismatch"));
        }
        let mut lists = Cursor::new(cols[VIA_LISTS]);
        let mut raw_fallback = RawFallbackReader::new(cols[VIA_FALLBACK], count)?;
        for (i, &key) in keys.iter().enumerate() {
            if bucket_of_key(key, VIA_BUCKET_BITS) != block.bucket {
                return Err(FormatError::new("via key bucket mismatch"));
            }
            let kind = cols[VIA_KINDS][i];
            let from_edges = decode_edge_list(&mut lists, edge_resolver)?;
            let via_edges = decode_edge_list(&mut lists, edge_resolver)?;
            let to_edges = decode_edge_list(&mut lists, edge_resolver)?;
            let raw_fb = raw_fallback.is_fallback(i);
            let rec = ViaRestrictionRecord {
                key,
                kind,
                from_edges,
                via_edges,
                to_edges,
            };
            let payload = if raw_fb {
                raw_fallback.next_payload()?
            } else {
                rec.encode()
            };
            records.push(RawRecord::new(RecordKind::ViaRestriction, key, payload));
        }
        lists.finish()?;
        raw_fallback.finish()?;
    }
    records.sort_by_key(|r| r.key);
    for pair in records.windows(2) {
        if pair[1].key <= pair[0].key {
            return Err(FormatError::new("unsorted or duplicate via key"));
        }
    }
    Ok(records)
}

fn decode_spatial(
    blocks: &[Block],
    edge_resolver: &StableResolver,
) -> Result<Vec<RawRecord>, FormatError> {
    let mut records = Vec::new();
    for block in blocks {
        let hdr = open_block(block)?;
        let cols = &hdr.columns;
        let count = hdr.record_count;
        let keys = decode_sorted_keys(cols[SPATIAL_KEYS], count)?;
        let mut lists = Cursor::new(cols[SPATIAL_LISTS]);
        let mut raw_fallback = RawFallbackReader::new(cols[SPATIAL_FALLBACK], count)?;
        for (i, &key) in keys.iter().enumerate() {
            if bucket_of_key(key, SPATIAL_BUCKET_BITS) != block.bucket {
                return Err(FormatError::new("spatial key bucket mismatch"));
            }
            let edges = decode_edge_list(&mut lists, edge_resolver)?;
            let raw_fb = raw_fallback.is_fallback(i);
            let rec = SpatialRecord { key, edges };
            let payload = if raw_fb {
                raw_fallback.next_payload()?
            } else {
                rec.encode()
            };
            records.push(RawRecord::new(RecordKind::Spatial, key, payload));
        }
        lists.finish()?;
        raw_fallback.finish()?;
    }
    records.sort_by_key(|r| r.key);
    for pair in records.windows(2) {
        if pair[1].key <= pair[0].key {
            return Err(FormatError::new("unsorted or duplicate spatial key"));
        }
    }
    Ok(records)
}

pub fn decode_pack3(chunks: &[Pack3Chunk]) -> Result<(Vec<RawRecord>, PackSummary), FormatError> {
    let sections = decompress_blocks(chunks)?;
    let (name_records, name_keys) = decode_names(&sections[0])?;
    let (node_keys, node_lats, node_lons, node_map) = decode_node_scalars(&sections[1])?;
    let name_resolver = StableResolver::from_keys(&name_keys, NAME_ID_BITS);
    let node_resolver = StableResolver::from_keys(&node_keys, NODE_ID_BITS);
    let geom_ids = collect_geom_ids(&sections[3])?;
    let (edge_keys, csr, geom_first) = decode_edges_pass1(
        &sections[2],
        &node_keys,
        &node_map,
        &node_resolver,
        &geom_ids,
    )?;
    let (geom_records, geom_keys) =
        decode_geometry(&sections[3], &node_lats, &node_lons, &geom_first)?;
    let geom_resolver = StableResolver::from_keys(&geom_keys, GEOM_ID_BITS);
    let edge_resolver = StableResolver::from_keys(&edge_keys, EDGE_ID_BITS);
    let edge_records = decode_edges_pass2(
        &sections[2],
        &node_resolver,
        &name_resolver,
        &geom_resolver,
        &edge_keys,
    )?;
    let node_records = decode_node_payloads(
        &sections[1],
        &node_keys,
        &node_map,
        &node_lats,
        &node_lons,
        &csr,
        &edge_keys,
        &edge_resolver,
    )?;
    let via_records = decode_via(&sections[4], &edge_resolver)?;
    let spatial_records = decode_spatial(&sections[5], &edge_resolver)?;
    let total = name_records.len()
        + node_records.len()
        + edge_records.len()
        + geom_records.len()
        + via_records.len()
        + spatial_records.len();
    let mut records = Vec::with_capacity(total);
    records.extend(name_records);
    records.extend(node_records);
    records.extend(edge_records);
    records.extend(geom_records);
    records.extend(via_records);
    records.extend(spatial_records);

    let mut hasher = Sha256::new();
    let mut counts = RecordCounts::default();
    for rec in &records {
        hasher.update([rec.kind as u8]);
        hasher.update(rec.key.to_le_bytes());
        let len = u32::try_from(rec.payload.len())
            .map_err(|_| FormatError::new("record payload too large"))?;
        hasher.update(len.to_le_bytes());
        hasher.update(&rec.payload);
        match rec.kind {
            RecordKind::Name => counts.name += 1,
            RecordKind::Node => counts.node += 1,
            RecordKind::Edge => counts.edge += 1,
            RecordKind::Geometry => counts.geometry += 1,
            RecordKind::ViaRestriction => counts.via_restriction += 1,
            RecordKind::Spatial => counts.spatial += 1,
        }
    }
    let root_hash: [u8; 32] = hasher.finalize().into();
    let file_sha256 = crate::pack::sha256(&serialize_pack3(chunks)?);
    Ok((
        records,
        PackSummary {
            root_hash,
            file_sha256,
            counts,
        },
    ))
}

pub fn read_pack3_file(path: &Path) -> Result<(Vec<RawRecord>, PackSummary), FormatError> {
    let chunks = read_pack3_chunks(path)?;
    decode_pack3(&chunks)
}
