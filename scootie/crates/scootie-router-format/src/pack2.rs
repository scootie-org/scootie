//! Compact columnar base pack v2 (`SCRPACK2`).
//!
//! Sections are per-record-kind, records stay sorted by key, cross-record keys
//! are converted to dense per-pack indices and every column is bit-packed or
//! varint encoded before a deterministic zstd frame. Derived values (keys,
//! node adjacency lists, geometry endpoints) are reconstructed when they match
//! the pack-wide convention, with explicit fallback columns for arbitrary
//! records. Decoding always produces the canonical model payload bytes, so
//! roots, counts, manifests, deltas and bucket sync are unchanged.

use std::collections::HashMap;
use std::io::{Read, Write};

use sha2::{Digest, Sha256};

use crate::codec::RawRecord;
use crate::model::*;
use crate::pack::{PackSummary, RecordCounts};
use crate::FormatError;

pub const BASE_MAGIC_V2: &[u8; 8] = b"SCRPACK2";

const PACK_VERSION_V2: u32 = 4;
const PACK_VERSION_V2_PRE_LLINDEX: u32 = 3;
const SECTION_COUNT: usize = 6;
const SECTION_ENTRY_LEN: usize = 36;
const HEADER_LEN: usize = 24 + SECTION_COUNT * SECTION_ENTRY_LEN;
const CODEC_ZSTD: u8 = 1;
const ZSTD_LEVEL: i32 = 12;
const MAX_SECTION_RAW: usize = 1_000_000_000;
const MAX_RECORDS: usize = 1_000_000_000;

const NO_IDX: u32 = u32::MAX;

// Section buffer column counts.
const NAME_COLS: usize = 5;
const NODE_COLS: usize = 9;
const EDGE_LEGACY_COLS: usize = 30;
const EDGE_PRE_LLINDEX_COLS: usize = 33;
const EDGE_COLS: usize = 34;
const GEOM_COLS: usize = 7;
const VIA_COLS: usize = 4;
const SPATIAL_COLS: usize = 3;

// ---------------------------------------------------------------------------
// Primitive encoding helpers

pub(crate) fn varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

pub(crate) fn zigzag(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

pub(crate) fn unzigzag(v: u64) -> i64 {
    ((v >> 1) as i64) ^ -((v & 1) as i64)
}

fn bits_needed(max: u64) -> u8 {
    if max == 0 {
        0
    } else {
        64 - max.leading_zeros() as u8
    }
}

fn ref_width(entities: usize) -> Result<u8, FormatError> {
    let max = (entities as u64)
        .checked_add(1)
        .ok_or_else(|| FormatError::new("too many records for dense reference"))?;
    Ok(bits_needed(max))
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

const NO_RAW_FALLBACK: &[u8] = &[0];

fn with_raw_fallback(mut cols: Vec<Vec<u8>>, raw_fallback: Vec<u8>) -> Vec<Vec<u8>> {
    if raw_fallback != NO_RAW_FALLBACK {
        cols.push(raw_fallback);
    }
    cols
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

pub(crate) struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    pub(crate) fn peek_u8(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    pub(crate) fn take(&mut self, len: usize) -> Result<&'a [u8], FormatError> {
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

    pub(crate) fn u64(&mut self) -> Result<u64, FormatError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    pub(crate) fn u8(&mut self) -> Result<u8, FormatError> {
        Ok(self.take(1)?[0])
    }

    pub(crate) fn var_u64(&mut self) -> Result<u64, FormatError> {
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

    pub(crate) fn finish(&self) -> Result<(), FormatError> {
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
    // The first key takes 8 bytes and every later key takes at least one.
    if data.len() < count + 7 {
        return Err(FormatError::new("key column is shorter than record count"));
    }
    let mut cursor = Cursor::new(data);
    let mut keys = Vec::with_capacity(count);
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
    let mut ways = Vec::new();
    ways.push(first);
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

fn worker_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 8)
}

// ---------------------------------------------------------------------------
// Dense reference columns

enum RefKey {
    Dense { idx: usize, key: u64 },
    Escape(u64),
}

impl RefKey {
    fn key(&self) -> u64 {
        match self {
            RefKey::Dense { key, .. } | RefKey::Escape(key) => *key,
        }
    }
    fn dense_idx(&self) -> Option<usize> {
        match self {
            RefKey::Dense { idx, .. } => Some(*idx),
            RefKey::Escape(_) => None,
        }
    }
}

fn write_dense_value(
    bw: &mut BitWriter,
    escapes: &mut Vec<u8>,
    key: u64,
    map: &HashMap<u64, u32>,
    entities: usize,
    width: u8,
) -> Option<usize> {
    let sentinel = entities as u64 + 1;
    match map.get(&key) {
        Some(&idx) => {
            bw.write(idx as u64 + 1, width);
            Some(idx as usize)
        }
        None => {
            bw.write(sentinel, width);
            escapes.extend_from_slice(&key.to_le_bytes());
            None
        }
    }
}

struct SparseRefEncoder {
    mask: Vec<u8>,
    bw: BitWriter,
    escapes: Vec<u8>,
}

impl SparseRefEncoder {
    fn new(count: usize) -> Self {
        Self {
            mask: vec![0; bitset_len(count)],
            bw: BitWriter::new(),
            escapes: Vec::new(),
        }
    }

    fn push(
        &mut self,
        index: usize,
        key: u64,
        map: &HashMap<u64, u32>,
        entities: usize,
        width: u8,
    ) -> Option<usize> {
        if key == 0 {
            return None;
        }
        set_bit(&mut self.mask, index);
        write_dense_value(&mut self.bw, &mut self.escapes, key, map, entities, width)
    }

    fn finish(self) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        (self.mask, self.bw.finish(), self.escapes)
    }
}

struct DenseRefReader<'a> {
    bw: BitReader<'a>,
    escapes: Cursor<'a>,
    keys: &'a [u64],
    width: u8,
}

impl<'a> DenseRefReader<'a> {
    fn new(
        values: &'a [u8],
        escapes: &'a [u8],
        keys: &'a [u64],
        count: usize,
    ) -> Result<Self, FormatError> {
        let width = ref_width(keys.len())?;
        if values.len() != bitpack_len(count, width)? {
            return Err(FormatError::new("dense reference column length mismatch"));
        }
        Ok(Self {
            bw: BitReader::new(values),
            escapes: Cursor::new(escapes),
            keys,
            width,
        })
    }

    fn next(&mut self) -> Result<RefKey, FormatError> {
        let value = self.bw.read(self.width)?;
        decode_dense_value(value, self.keys, &mut self.escapes)
    }

    pub(crate) fn finish(&self) -> Result<(), FormatError> {
        self.escapes.finish()
    }
}

struct SparseRefReader<'a> {
    mask: &'a [u8],
    bw: BitReader<'a>,
    escapes: Cursor<'a>,
    keys: &'a [u64],
    width: u8,
    index: usize,
    count: usize,
}

impl<'a> SparseRefReader<'a> {
    fn new(
        mask: &'a [u8],
        values: &'a [u8],
        escapes: &'a [u8],
        keys: &'a [u64],
        count: usize,
    ) -> Result<Self, FormatError> {
        validate_bitset(mask, count)?;
        let width = ref_width(keys.len())?;
        let nonzero = popcount(mask);
        if values.len() != bitpack_len(nonzero, width)? {
            return Err(FormatError::new("sparse reference column length mismatch"));
        }
        Ok(Self {
            mask,
            bw: BitReader::new(values),
            escapes: Cursor::new(escapes),
            keys,
            width,
            index: 0,
            count,
        })
    }

    fn next(&mut self) -> Result<Option<RefKey>, FormatError> {
        if self.index >= self.count {
            return Err(FormatError::new("sparse reference column exhausted"));
        }
        let i = self.index;
        self.index += 1;
        if !get_bit(self.mask, i) {
            return Ok(None);
        }
        let value = self.bw.read(self.width)?;
        if value == 0 {
            return Err(FormatError::new("zero dense reference value"));
        }
        Ok(Some(decode_dense_value(
            value,
            self.keys,
            &mut self.escapes,
        )?))
    }

    pub(crate) fn finish(&self) -> Result<(), FormatError> {
        if self.index != self.count {
            return Err(FormatError::new("sparse reference column under-read"));
        }
        self.escapes.finish()
    }
}

fn decode_dense_value(
    value: u64,
    keys: &[u64],
    escapes: &mut Cursor<'_>,
) -> Result<RefKey, FormatError> {
    if value == 0 {
        return Err(FormatError::new("invalid dense reference 0"));
    }
    let entities = keys.len() as u64;
    let sentinel = entities + 1;
    if value == sentinel {
        return Ok(RefKey::Escape(escapes.u64()?));
    }
    if value <= entities {
        let idx = (value - 1) as usize;
        return Ok(RefKey::Dense {
            idx,
            key: keys[idx],
        });
    }
    Err(FormatError::new("dense reference out of range"))
}

// ---------------------------------------------------------------------------
// Dense edge lists (delta-varint with escape fallback)

fn encode_edge_list(out: &mut Vec<u8>, keys: &[u64], map: &HashMap<u64, u32>) {
    varint(out, keys.len() as u64);
    let mut prev = 0i64;
    for &key in keys {
        match map.get(&key) {
            Some(&idx) => {
                let delta = idx as i64 - prev;
                varint(out, zigzag(delta) + 1);
                prev = idx as i64;
            }
            None => {
                varint(out, 0);
                out.extend_from_slice(&key.to_le_bytes());
            }
        }
    }
}

fn decode_edge_list(cursor: &mut Cursor<'_>, edge_keys: &[u64]) -> Result<Vec<u64>, FormatError> {
    let len_u64 = cursor.var_u64()?;
    let len =
        usize::try_from(len_u64).map_err(|_| FormatError::new("edge list length too large"))?;
    if len > cursor.remaining() {
        return Err(FormatError::new("edge list length exceeds column"));
    }
    let mut out = Vec::with_capacity(len.min(1024));
    let mut prev = 0i64;
    for _ in 0..len {
        let value = cursor.var_u64()?;
        if value == 0 {
            out.push(cursor.u64()?);
        } else {
            let delta = unzigzag(value - 1);
            let idx = prev
                .checked_add(delta)
                .ok_or_else(|| FormatError::new("edge reference delta overflow"))?;
            if idx < 0 || idx as usize >= edge_keys.len() {
                return Err(FormatError::new("edge reference out of range"));
            }
            out.push(edge_keys[idx as usize]);
            prev = idx;
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// zstd section framing

pub(crate) fn zstd_compress(data: &[u8], level: i32) -> Result<Vec<u8>, FormatError> {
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

pub(crate) fn zstd_decompress_exact(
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

fn compress_section(columns: Vec<Vec<u8>>) -> Result<(Vec<u8>, usize), FormatError> {
    let mut raw = Vec::new();
    raw.extend_from_slice(&(columns.len() as u32).to_le_bytes());
    for col in &columns {
        let len = u32::try_from(col.len())
            .map_err(|_| FormatError::new("column is too large for v2 pack"))?;
        raw.extend_from_slice(&len.to_le_bytes());
    }
    for col in &columns {
        raw.extend_from_slice(col);
    }
    if raw.len() > MAX_SECTION_RAW {
        return Err(FormatError::new("uncompressed section is too large"));
    }
    let compressed = zstd_compress(&raw, ZSTD_LEVEL)?;
    Ok((compressed, raw.len()))
}

fn decompress_section(compressed: &[u8], raw_len: u64) -> Result<Vec<u8>, FormatError> {
    zstd_decompress_exact(compressed, raw_len, MAX_SECTION_RAW, "base pack section")
}

fn parse_columns(data: &[u8], expected: usize) -> Result<Vec<&[u8]>, FormatError> {
    let mut cursor = Cursor::new(data);
    let count_bytes = cursor.take(4)?;
    let count = u32::from_le_bytes(count_bytes.try_into().unwrap()) as usize;
    let legacy_without_fallback = count + 1 == expected;
    if count != expected && !legacy_without_fallback {
        return Err(FormatError::new(format!(
            "section has {count} columns, expected {expected}"
        )));
    }
    let mut lens = Vec::with_capacity(expected);
    let mut total = 0usize;
    for _ in 0..count {
        let len_bytes = cursor.take(4)?;
        let len = u32::from_le_bytes(len_bytes.try_into().unwrap()) as usize;
        total = total
            .checked_add(len)
            .ok_or_else(|| FormatError::new("section column length overflow"))?;
        lens.push(len);
    }
    if cursor.remaining() != total {
        return Err(FormatError::new("section column table does not match body"));
    }
    let mut cols = Vec::with_capacity(expected);
    for len in lens {
        cols.push(cursor.take(len)?);
    }
    cursor.finish()?;
    if legacy_without_fallback {
        cols.push(NO_RAW_FALLBACK);
    }
    Ok(cols)
}

fn parse_edge_columns(data: &[u8]) -> Result<(Vec<&[u8]>, bool, bool), FormatError> {
    let mut cursor = Cursor::new(data);
    let count = u32::from_le_bytes(cursor.take(4)?.try_into().unwrap()) as usize;
    if count == EDGE_LEGACY_COLS - 1 || count == EDGE_LEGACY_COLS {
        Ok((parse_columns(data, EDGE_LEGACY_COLS)?, true, false))
    } else if count == EDGE_PRE_LLINDEX_COLS - 1 || count == EDGE_PRE_LLINDEX_COLS {
        Ok((parse_columns(data, EDGE_PRE_LLINDEX_COLS)?, false, false))
    } else {
        Ok((parse_columns(data, EDGE_COLS)?, false, true))
    }
}

// ---------------------------------------------------------------------------
// Encoder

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
const EDGE_LANE_COUNT: usize = 29;
const EDGE_NAME_CONSISTENCY: usize = 30;
const EDGE_NAMES: usize = 31;
const EDGE_LLINDEX: usize = 32;
const EDGE_FALLBACK: usize = 33;
const EDGE_PRE_LLINDEX_FALLBACK: usize = 32;

pub fn encode_pack(sorted: &[&RawRecord]) -> Result<Vec<u8>, FormatError> {
    let total = sorted.len();
    let mut ranges = [(0usize, 0usize); SECTION_COUNT];
    let mut pos = 0usize;
    for (kind_idx, range) in ranges.iter_mut().enumerate() {
        let start = pos;
        while pos < total && sorted[pos].kind.index() == kind_idx {
            pos += 1;
        }
        *range = (start, pos);
    }
    if pos != total {
        return Err(FormatError::new("records are not sorted by (kind, key)"));
    }
    let mut kind_keys: Vec<Vec<u64>> = Vec::with_capacity(SECTION_COUNT);
    for &(start, end) in &ranges {
        if end - start > MAX_RECORDS {
            return Err(FormatError::new("too many records in one section"));
        }
        let mut keys = Vec::with_capacity(end - start);
        let mut prev: Option<u64> = None;
        for rec in &sorted[start..end] {
            if let Some(p) = prev {
                if rec.key <= p {
                    return Err(FormatError::new("duplicate or unsorted record key"));
                }
            }
            prev = Some(rec.key);
            keys.push(rec.key);
        }
        kind_keys.push(keys);
    }
    let name_keys = &kind_keys[0];
    let node_keys = &kind_keys[1];
    let edge_keys = &kind_keys[2];
    let geom_keys = &kind_keys[3];
    let via_keys = &kind_keys[4];
    let spatial_keys = &kind_keys[5];

    // ---- Name section -----------------------------------------------------
    let mut name_state = BitWriter::new();
    let mut name_exc = Vec::new();
    let mut name_lens = Vec::new();
    let mut name_text = Vec::new();
    let mut name_fallback = RawFallbackWriter::new(name_keys.len());
    {
        let (start, end) = ranges[0];
        for (i, rec) in sorted[start..end].iter().enumerate() {
            match NameRecord::decode(&rec.payload) {
                Ok(name) => {
                    let text_bytes = name.text.as_bytes();
                    let name_hash = derive_content_key(b"name", text_bytes);
                    let state = if name_hash == rec.key {
                        1u64
                    } else {
                        let ref_hash = derive_content_key(b"ref", text_bytes);
                        if ref_hash == rec.key {
                            2u64
                        } else {
                            name_exc.extend_from_slice(&rec.key.to_le_bytes());
                            0u64
                        }
                    };
                    name_state.write(state, 2);
                    if text_bytes.len() > u32::MAX as usize {
                        return Err(FormatError::new("name is too long"));
                    }
                    varint(&mut name_lens, text_bytes.len() as u64);
                    name_text.extend_from_slice(text_bytes);
                }
                Err(_) => {
                    name_fallback.mark(i, &rec.payload);
                    name_state.write(0, 2);
                    name_exc.extend_from_slice(&rec.key.to_le_bytes());
                    varint(&mut name_lens, 0);
                }
            }
        }
    }
    let name_section = with_raw_fallback(
        vec![name_state.finish(), name_exc, name_lens, name_text],
        name_fallback.finish(),
    );

    // Dense lookup maps for edge references.
    let make_map = |keys: &[u64]| -> Result<HashMap<u64, u32>, FormatError> {
        if keys.len() > u32::MAX as usize {
            return Err(FormatError::new("too many entities for dense index"));
        }
        Ok(keys
            .iter()
            .enumerate()
            .map(|(i, &k)| (k, i as u32))
            .collect())
    };
    let name_map = make_map(name_keys)?;
    let node_map = make_map(node_keys)?;
    let geom_map = make_map(geom_keys)?;

    // ---- Edge section (also captures geometry endpoints + node CSR) -------
    let edge_count = edge_keys.len();
    if edge_count > u32::MAX as usize || node_keys.len() > u32::MAX as usize {
        return Err(FormatError::new("too many records for dense index"));
    }
    let node_width = ref_width(node_keys.len())?;
    let name_width = ref_width(name_keys.len())?;
    let geom_width = ref_width(geom_keys.len())?;
    let node_sentinel = node_keys.len() as u64 + 1;

    let mut edge_key_bits = vec![0u8; bitset_len(edge_count)];
    let mut edge_key_exc = Vec::new();
    let mut from_bw = BitWriter::new();
    let mut from_esc = Vec::new();
    let mut to_bw = BitWriter::new();
    let mut to_esc = Vec::new();
    let mut geom_enc = SparseRefEncoder::new(edge_count);
    let mut name_enc = SparseRefEncoder::new(edge_count);
    let mut ref_enc = SparseRefEncoder::new(edge_count);
    let mut way_ids: Vec<u64> = Vec::with_capacity(edge_count);
    let mut speed_col = Vec::new();
    let mut limit_col = Vec::with_capacity(edge_count);
    let mut length_col = Vec::new();
    let mut grade_col = Vec::with_capacity(edge_count);
    let mut class_col = Vec::with_capacity(edge_count);
    let mut use_col = Vec::with_capacity(edge_count);
    let mut surface_col = Vec::with_capacity(edge_count);
    let mut density_col = Vec::with_capacity(edge_count);
    let mut flags_col = Vec::new();
    let mut access_forward_col = Vec::new();
    let mut access_reverse_col = Vec::new();
    let mut lane_col = Vec::with_capacity(edge_count);
    let mut name_consistency_col = Vec::with_capacity(edge_count);
    let mut names_col = Vec::new();
    let mut llindex_col = Vec::new();
    let mut rev_bits = vec![0u8; bitset_len(edge_count)];
    let mut edge_from_idx = vec![NO_IDX; edge_count];
    let mut edge_to_idx = vec![NO_IDX; edge_count];
    let mut geom_first_from = vec![NO_IDX; geom_keys.len()];
    let mut geom_first_to = vec![NO_IDX; geom_keys.len()];
    let mut geom_first_rev = vec![0u8; geom_keys.len()];
    let mut edge_fallback = RawFallbackWriter::new(edge_count);

    {
        let (start, end) = ranges[2];
        for (i, rec) in sorted[start..end].iter().enumerate() {
            let edge = match EdgeRecord::decode(rec.key, &rec.payload) {
                Ok(edge) => edge,
                Err(_) => {
                    edge_fallback.mark(i, &rec.payload);
                    from_bw.write(node_sentinel, node_width);
                    from_esc.extend_from_slice(&0u64.to_le_bytes());
                    to_bw.write(node_sentinel, node_width);
                    to_esc.extend_from_slice(&0u64.to_le_bytes());
                    let _ = geom_enc.push(i, 0, &geom_map, geom_keys.len(), geom_width);
                    let _ = name_enc.push(i, 0, &name_map, name_keys.len(), name_width);
                    let _ = ref_enc.push(i, 0, &name_map, name_keys.len(), name_width);
                    edge_key_exc.extend_from_slice(&rec.key.to_le_bytes());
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
                    lane_col.push(0);
                    name_consistency_col.push(0);
                    varint(&mut names_col, 0);
                    varint(&mut llindex_col, 0);
                    continue;
                }
            };
            let rev = edge.geom_reversed;
            // from/to node references
            let from_resolved = match node_map.get(&edge.from) {
                Some(&idx) => {
                    from_bw.write(idx as u64 + 1, node_width);
                    edge_from_idx[i] = idx;
                    true
                }
                None => {
                    from_bw.write(node_sentinel, node_width);
                    from_esc.extend_from_slice(&edge.from.to_le_bytes());
                    false
                }
            };
            let to_resolved = match node_map.get(&edge.to) {
                Some(&idx) => {
                    to_bw.write(idx as u64 + 1, node_width);
                    edge_to_idx[i] = idx;
                    true
                }
                None => {
                    to_bw.write(node_sentinel, node_width);
                    to_esc.extend_from_slice(&edge.to.to_le_bytes());
                    false
                }
            };
            // geom reference (optional)
            let geom_idx = geom_enc.push(i, edge.geom_key, &geom_map, geom_keys.len(), geom_width);
            let _ = name_enc.push(i, edge.name_key, &name_map, name_keys.len(), name_width);
            let _ = ref_enc.push(i, edge.ref_key, &name_map, name_keys.len(), name_width);
            if let Some(gidx) = geom_idx {
                if from_resolved && to_resolved && geom_first_from[gidx] == NO_IDX {
                    geom_first_from[gidx] = edge_from_idx[i];
                    geom_first_to[gidx] = edge_to_idx[i];
                    geom_first_rev[gidx] = u8::from(rev);
                }
            }
            let derived = derive_edge_key(edge.way_id, edge.from, edge.to, rev);
            if derived == rec.key {
                set_bit(&mut edge_key_bits, i);
            } else {
                edge_key_exc.extend_from_slice(&rec.key.to_le_bytes());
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
            lane_col.push(edge.lane_count);
            name_consistency_col.push(edge.name_consistency);
            varint(&mut names_col, edge.names.len() as u64);
            for name in &edge.names {
                let route = u64::from(name.is_route_number);
                if let Some(&idx) = name_map.get(&name.key) {
                    varint(&mut names_col, ((idx as u64 + 1) << 1) | route);
                } else {
                    varint(&mut names_col, route);
                    varint(&mut names_col, name.key);
                }
            }
            varint(&mut llindex_col, edge.llindex as u64);
            if rev {
                set_bit(&mut rev_bits, i);
            }
        }
    }
    drop(name_map);
    drop(node_map);
    drop(geom_map);

    // Way dictionary + dense way index column.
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
    drop(way_ids);
    drop(way_map);
    drop(unique_ways);

    let (geom_mask, geom_values, geom_escapes) = geom_enc.finish();
    let (name_mask, name_values, name_escapes) = name_enc.finish();
    let (ref_mask, ref_values, ref_escapes) = ref_enc.finish();
    let mut edge_cols = vec![
        edge_key_bits,
        edge_key_exc,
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
        lane_col,
        name_consistency_col,
        names_col,
        llindex_col,
    ];
    edge_cols.push(edge_fallback.finish());
    debug_assert_eq!(edge_cols.len(), EDGE_COLS);
    let edge_section = edge_cols;

    // CSR for node derivation and node fallback encoding.
    let csr = build_csr(node_keys.len(), edge_count, &edge_from_idx, &edge_to_idx);
    drop(edge_from_idx);
    drop(edge_to_idx);

    let mut edge_map: HashMap<u64, u32> = HashMap::with_capacity(edge_keys.len());
    for (i, &k) in edge_keys.iter().enumerate() {
        edge_map.insert(k, i as u32);
    }

    // ---- Node section -----------------------------------------------------
    let node_count = node_keys.len();
    let mut node_lats: Vec<i32> = Vec::with_capacity(node_count);
    let mut node_lons: Vec<i32> = Vec::with_capacity(node_count);
    let node_cols = {
        let mut lat_col = Vec::new();
        let mut lon_col = Vec::new();
        let mut density_col = Vec::with_capacity(node_count);
        let mut flags_col = Vec::new();
        let mut derived_bits = vec![0u8; bitset_len(node_count)];
        let mut fallback = Vec::new();
        let mut turn_col = Vec::new();
        let mut prev_lat = 0i64;
        let mut prev_lon = 0i64;
        let mut raw_fallback = RawFallbackWriter::new(node_count);
        let (start, end) = ranges[1];
        for (i, rec) in sorted[start..end].iter().enumerate() {
            let node = match NodeRecord::decode(rec.key, &rec.payload) {
                Ok(node) => node,
                Err(_) => {
                    raw_fallback.mark(i, &rec.payload);
                    node_lats.push(0);
                    node_lons.push(0);
                    varint(&mut lat_col, zigzag(-prev_lat));
                    varint(&mut lon_col, zigzag(-prev_lon));
                    prev_lat = 0;
                    prev_lon = 0;
                    density_col.push(0);
                    varint(&mut flags_col, 0);
                    encode_edge_list(&mut fallback, &[], &edge_map);
                    encode_edge_list(&mut fallback, &[], &edge_map);
                    continue;
                }
            };
            node_lats.push(node.lat_e7);
            node_lons.push(node.lon_e7);
            varint(&mut lat_col, zigzag(node.lat_e7 as i64 - prev_lat));
            varint(&mut lon_col, zigzag(node.lon_e7 as i64 - prev_lon));
            prev_lat = node.lat_e7 as i64;
            prev_lon = node.lon_e7 as i64;
            density_col.push(node.density);
            varint(&mut flags_col, node.flags as u64);
            turn_col.extend_from_slice(&node.turn_matrix);
            let in_exp = &csr.in_edges[csr.in_offsets[i] as usize..csr.in_offsets[i + 1] as usize];
            let out_exp =
                &csr.out_edges[csr.out_offsets[i] as usize..csr.out_offsets[i + 1] as usize];
            let derived = list_matches(&node.incoming, in_exp, &edge_map)
                && list_matches(&node.outgoing, out_exp, &edge_map);
            if derived {
                set_bit(&mut derived_bits, i);
            } else {
                encode_edge_list(&mut fallback, &node.incoming, &edge_map);
                encode_edge_list(&mut fallback, &node.outgoing, &edge_map);
            }
        }
        let keys_col = encode_sorted_keys(node_keys)?;
        with_raw_fallback(
            vec![
                keys_col,
                lat_col,
                lon_col,
                density_col,
                flags_col,
                derived_bits,
                fallback,
                turn_col,
            ],
            raw_fallback.finish(),
        )
    };
    debug_assert!(node_cols.len() <= NODE_COLS);
    let node_section = node_cols;

    // ---- Geometry section -------------------------------------------------
    let geom_section;
    {
        let geom_count = geom_keys.len();
        let mut counts_col = Vec::new();
        let mut derived_bits = vec![0u8; bitset_len(geom_count)];
        let mut lat_col = Vec::new();
        let mut lon_col = Vec::new();
        let mut key_bits = vec![0u8; bitset_len(geom_count)];
        let mut key_exc = Vec::new();
        let mut raw_fallback = RawFallbackWriter::new(geom_count);
        let (start, end) = ranges[3];
        for (i, rec) in sorted[start..end].iter().enumerate() {
            let geom = match GeometryRecord::decode(&rec.payload) {
                Ok(geom) => geom,
                Err(_) => {
                    raw_fallback.mark(i, &rec.payload);
                    varint(&mut counts_col, 0);
                    key_exc.extend_from_slice(&rec.key.to_le_bytes());
                    continue;
                }
            };
            let pc = geom.points.len();
            if pc > u32::MAX as usize {
                return Err(FormatError::new("geometry has too many points"));
            }
            varint(&mut counts_col, pc as u64);
            let mut derived = false;
            if pc >= 2 && geom_first_from[i] != NO_IDX && geom_first_to[i] != NO_IDX {
                let fi = geom_first_from[i] as usize;
                let ti = geom_first_to[i] as usize;
                if fi < node_count && ti < node_count {
                    let f = Point::new(node_lats[fi], node_lons[fi]);
                    let t = Point::new(node_lats[ti], node_lons[ti]);
                    let (start_pt, end_pt) = if geom_first_rev[i] != 0 {
                        (t, f)
                    } else {
                        (f, t)
                    };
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
        let geom_cols = with_raw_fallback(
            vec![
                counts_col,
                derived_bits,
                lat_col,
                lon_col,
                key_bits,
                key_exc,
            ],
            raw_fallback.finish(),
        );
        debug_assert!(geom_cols.len() <= GEOM_COLS);
        geom_section = geom_cols;
    }

    // ---- Via restriction section -----------------------------------------
    let via_section;
    {
        let mut kinds_col = Vec::with_capacity(via_keys.len());
        let mut lists_col = Vec::new();
        let mut raw_fallback = RawFallbackWriter::new(via_keys.len());
        let (start, end) = ranges[4];
        for (i, rec) in sorted[start..end].iter().enumerate() {
            match ViaRestrictionRecord::decode(rec.key, &rec.payload) {
                Ok(via) => {
                    kinds_col.push(via.kind);
                    encode_edge_list(&mut lists_col, &via.from_edges, &edge_map);
                    encode_edge_list(&mut lists_col, &via.via_edges, &edge_map);
                    encode_edge_list(&mut lists_col, &via.to_edges, &edge_map);
                }
                Err(_) => {
                    raw_fallback.mark(i, &rec.payload);
                    kinds_col.push(0);
                    encode_edge_list(&mut lists_col, &[], &edge_map);
                    encode_edge_list(&mut lists_col, &[], &edge_map);
                    encode_edge_list(&mut lists_col, &[], &edge_map);
                }
            }
        }
        via_section = with_raw_fallback(
            vec![encode_sorted_keys(via_keys)?, kinds_col, lists_col],
            raw_fallback.finish(),
        );
    }

    // ---- Spatial section --------------------------------------------------
    let spatial_section;
    {
        let mut lists_col = Vec::new();
        let mut raw_fallback = RawFallbackWriter::new(spatial_keys.len());
        let (start, end) = ranges[5];
        for (i, rec) in sorted[start..end].iter().enumerate() {
            match SpatialRecord::decode(rec.key, &rec.payload) {
                Ok(spatial) => {
                    encode_edge_list(&mut lists_col, &spatial.edges, &edge_map);
                }
                Err(_) => {
                    raw_fallback.mark(i, &rec.payload);
                    encode_edge_list(&mut lists_col, &[], &edge_map);
                }
            }
        }
        spatial_section = with_raw_fallback(
            vec![encode_sorted_keys(spatial_keys)?, lists_col],
            raw_fallback.finish(),
        );
    }

    let sections = vec![
        name_section,
        node_section,
        edge_section,
        geom_section,
        via_section,
        spatial_section,
    ];
    debug_assert_eq!(sections.len(), SECTION_COUNT);
    let mut compressed: Vec<(Vec<u8>, usize)> = Vec::with_capacity(SECTION_COUNT);
    for cols in sections {
        compressed.push(compress_section(cols)?);
    }
    let mut file = Vec::new();
    file.extend_from_slice(BASE_MAGIC_V2);
    file.extend_from_slice(&PACK_VERSION_V2.to_le_bytes());
    file.extend_from_slice(&(SECTION_COUNT as u32).to_le_bytes());
    file.extend_from_slice(&0u32.to_le_bytes());
    file.extend_from_slice(&0u32.to_le_bytes());
    let mut offset = HEADER_LEN as u64;
    for (i, (comp, raw_len)) in compressed.iter().enumerate() {
        let (start, end) = ranges[i];
        let count = (end - start) as u64;
        file.push((i + 1) as u8);
        file.push(CODEC_ZSTD);
        file.extend_from_slice(&0u16.to_le_bytes());
        file.extend_from_slice(&count.to_le_bytes());
        file.extend_from_slice(&(*raw_len as u64).to_le_bytes());
        file.extend_from_slice(&(comp.len() as u64).to_le_bytes());
        file.extend_from_slice(&offset.to_le_bytes());
        offset = offset
            .checked_add(comp.len() as u64)
            .ok_or_else(|| FormatError::new("base pack size overflow"))?;
    }
    debug_assert_eq!(file.len(), HEADER_LEN);
    for (comp, _) in compressed {
        file.extend_from_slice(&comp);
    }
    Ok(file)
}

// ---------------------------------------------------------------------------
// Decoder

pub fn decode_pack(data: &[u8]) -> Result<(Vec<RawRecord>, PackSummary), FormatError> {
    if data.len() < 8 {
        return Err(FormatError::new("base pack is too short"));
    }
    if &data[..8] != BASE_MAGIC_V2 {
        return Err(FormatError::new("bad base pack magic"));
    }
    if data.len() < HEADER_LEN + 32 {
        return Err(FormatError::new("base pack is too short"));
    }
    let version = u32::from_le_bytes(data[8..12].try_into().unwrap());
    if version != PACK_VERSION_V2 && version != PACK_VERSION_V2_PRE_LLINDEX {
        return Err(FormatError::new(format!(
            "unsupported base pack version {version}"
        )));
    }
    let section_count = u32::from_le_bytes(data[12..16].try_into().unwrap()) as usize;
    if section_count != SECTION_COUNT {
        return Err(FormatError::new(format!(
            "unsupported base pack section count {section_count}"
        )));
    }
    let flags = u32::from_le_bytes(data[16..20].try_into().unwrap());
    let reserved = u32::from_le_bytes(data[20..24].try_into().unwrap());
    if flags != 0 || reserved != 0 {
        return Err(FormatError::new("unsupported base pack header flags"));
    }
    let body_end = data.len() - 32;
    let actual_hash = sha256_bytes(&data[..body_end]);
    if actual_hash != data[body_end..] {
        return Err(FormatError::new("base pack SHA-256 mismatch"));
    }

    struct SectionEntry {
        count: usize,
        raw_len: u64,
        comp_len: usize,
        offset: usize,
    }
    let mut entries = Vec::with_capacity(SECTION_COUNT);
    let mut expected_offset = HEADER_LEN;
    for i in 0..SECTION_COUNT {
        let base = 24 + i * SECTION_ENTRY_LEN;
        let kind = data[base];
        let codec = data[base + 1];
        let entry_reserved = u16::from_le_bytes(data[base + 2..base + 4].try_into().unwrap());
        if kind as usize != i + 1 || codec != CODEC_ZSTD || entry_reserved != 0 {
            return Err(FormatError::new("bad base pack section table entry"));
        }
        let count_u64 = u64::from_le_bytes(data[base + 4..base + 12].try_into().unwrap());
        let raw_len = u64::from_le_bytes(data[base + 12..base + 20].try_into().unwrap());
        let comp_len_u64 = u64::from_le_bytes(data[base + 20..base + 28].try_into().unwrap());
        let offset_u64 = u64::from_le_bytes(data[base + 28..base + 36].try_into().unwrap());
        if count_u64 > MAX_RECORDS as u64 {
            return Err(FormatError::new("base pack record count is unreasonable"));
        }
        if raw_len > MAX_SECTION_RAW as u64 || count_u64 > raw_len {
            return Err(FormatError::new(
                "base pack section count exceeds payload size",
            ));
        }
        let count = count_u64 as usize;
        let comp_len = usize::try_from(comp_len_u64)
            .map_err(|_| FormatError::new("base pack section length overflow"))?;
        let offset = usize::try_from(offset_u64)
            .map_err(|_| FormatError::new("base pack section offset overflow"))?;
        if offset != expected_offset {
            return Err(FormatError::new(
                "base pack section table does not match layout",
            ));
        }
        let end = offset
            .checked_add(comp_len)
            .ok_or_else(|| FormatError::new("base pack section offset overflow"))?;
        if end > body_end {
            return Err(FormatError::new("truncated base pack section"));
        }
        expected_offset = end;
        entries.push(SectionEntry {
            count,
            raw_len,
            comp_len,
            offset,
        });
    }
    if expected_offset != body_end {
        return Err(FormatError::new(
            "base pack section table does not match file length",
        ));
    }

    let mut sections: Vec<Vec<u8>> = Vec::with_capacity(SECTION_COUNT);
    for entry in &entries {
        sections.push(decompress_section(
            &data[entry.offset..entry.offset + entry.comp_len],
            entry.raw_len,
        )?);
    }
    let name_cols = parse_columns(&sections[0], NAME_COLS)?;
    let node_cols = parse_columns(&sections[1], NODE_COLS)?;
    let (edge_cols, legacy_edge_cols, has_llindex) = parse_edge_columns(&sections[2])?;
    let geom_cols = parse_columns(&sections[3], GEOM_COLS)?;
    let via_cols = parse_columns(&sections[4], VIA_COLS)?;
    let spatial_cols = parse_columns(&sections[5], SPATIAL_COLS)?;

    let mut records: Vec<RawRecord> = Vec::new();

    // ---- Names ------------------------------------------------------------
    let name_keys = {
        let count = entries[0].count;
        if name_cols[0].len() != bitpack_len(count, 2)? {
            return Err(FormatError::new("name key state column length mismatch"));
        }
        if count > name_cols[2].len() {
            return Err(FormatError::new("name length column shorter than count"));
        }
        let mut states = BitReader::new(name_cols[0]);
        let mut exceptions = Cursor::new(name_cols[1]);
        let mut lens = Cursor::new(name_cols[2]);
        let mut text = Cursor::new(name_cols[3]);
        let mut raw_fallback = RawFallbackReader::new(name_cols[4], count)?;
        let mut keys = Vec::with_capacity(count.min(1_000_000));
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
            keys.push(key);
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
        keys
    };
    let _ = &name_keys;

    // ---- Node scalar columns (keys, lat, lon) -----------------------------
    let node_count = entries[1].count;
    let node_keys = decode_sorted_keys(node_cols[0], node_count)?;
    let (node_lats, node_lons) = {
        if node_count > node_cols[1].len() || node_count > node_cols[2].len() {
            return Err(FormatError::new("node coordinate column too short"));
        }
        let mut lat_cur = Cursor::new(node_cols[1]);
        let mut lon_cur = Cursor::new(node_cols[2]);
        let mut lats = Vec::with_capacity(node_count);
        let mut lons = Vec::with_capacity(node_count);
        let mut prev_lat = 0i64;
        let mut prev_lon = 0i64;
        for _ in 0..node_count {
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
            lats.push(lat as i32);
            lons.push(lon as i32);
            prev_lat = lat;
            prev_lon = lon;
        }
        lat_cur.finish()?;
        lon_cur.finish()?;
        (lats, lons)
    };

    // ---- Edge pass 1: dense refs, keys, geometry first edge, CSR ----------
    let edge_count = entries[2].count;
    if edge_count > u32::MAX as usize {
        return Err(FormatError::new("too many edge records"));
    }
    let geom_count = entries[3].count;
    let edge_keys: Vec<u64>;
    let edge_from_keys: Vec<u64>;
    let edge_to_keys: Vec<u64>;
    let edge_way_ids: Vec<u64>;
    let geom_first_from: Vec<u32>;
    let geom_first_to: Vec<u32>;
    let geom_first_rev: Vec<u8>;
    let csr: Csr;
    {
        validate_bitset(edge_cols[EDGE_KEY_DERIVED], edge_count)?;
        let mut key_exc = Cursor::new(edge_cols[EDGE_KEY_EXCEPTIONS]);
        let mut from_reader = DenseRefReader::new(
            edge_cols[EDGE_FROM],
            edge_cols[EDGE_FROM_ESC],
            &node_keys,
            edge_count,
        )?;
        let mut to_reader = DenseRefReader::new(
            edge_cols[EDGE_TO],
            edge_cols[EDGE_TO_ESC],
            &node_keys,
            edge_count,
        )?;
        let way_ids = decode_way_ids(edge_cols[EDGE_WAY_DICT])?;
        let way_width = if way_ids.len() <= 1 {
            0
        } else {
            bits_needed((way_ids.len() - 1) as u64)
        };
        if edge_cols[EDGE_WAY_INDEX].len() != bitpack_len(edge_count, way_width)? {
            return Err(FormatError::new("way index column length mismatch"));
        }
        let mut way_reader = BitReader::new(edge_cols[EDGE_WAY_INDEX]);
        validate_bitset(edge_cols[EDGE_REVERSED], edge_count)?;
        // Keys are not needed for dense geometry indices in pass 1; dummy
        // keys of the right count let the shared reader validate indices.
        let geom_keys_dummy = vec![0u64; geom_count];
        let mut geom_reader = SparseRefReader::new(
            edge_cols[EDGE_GEOM_MASK],
            edge_cols[EDGE_GEOM],
            edge_cols[EDGE_GEOM_ESC],
            &geom_keys_dummy,
            edge_count,
        )?;
        // SparseRefReader::new already validated mask/value lengths.
        let mut keys = vec![0u64; edge_count];
        let mut from_keys = Vec::with_capacity(edge_count);
        let mut to_keys = Vec::with_capacity(edge_count);
        let mut way_id_list = Vec::with_capacity(edge_count);
        let mut from_idx = vec![NO_IDX; edge_count];
        let mut to_idx = vec![NO_IDX; edge_count];
        let mut first_from = vec![NO_IDX; geom_count];
        let mut first_to = vec![NO_IDX; geom_count];
        let mut first_rev = vec![0u8; geom_count];

        for i in 0..edge_count {
            let rev = get_bit(edge_cols[EDGE_REVERSED], i);
            let from_ref = from_reader.next()?;
            let to_ref = to_reader.next()?;
            let from_key = from_ref.key();
            let to_key = to_ref.key();
            from_keys.push(from_key);
            to_keys.push(to_key);
            if let Some(idx) = from_ref.dense_idx() {
                from_idx[i] = idx as u32;
            }
            if let Some(idx) = to_ref.dense_idx() {
                to_idx[i] = idx as u32;
            }
            let geom_idx = match geom_reader.next()? {
                Some(refkey) => refkey.dense_idx(),
                None => None,
            };
            if let Some(gidx) = geom_idx {
                if from_idx[i] != NO_IDX && to_idx[i] != NO_IDX && first_from[gidx] == NO_IDX {
                    first_from[gidx] = from_idx[i];
                    first_to[gidx] = to_idx[i];
                    first_rev[gidx] = u8::from(rev);
                }
            }
            let way_index = way_reader.read(way_width)?;
            if way_index as usize >= way_ids.len() {
                return Err(FormatError::new("way index out of range"));
            }
            let way_id = way_ids[way_index as usize];
            way_id_list.push(way_id);
            if !get_bit(edge_cols[EDGE_KEY_DERIVED], i) {
                keys[i] = key_exc.u64()?;
            }
        }
        from_reader.finish()?;
        to_reader.finish()?;
        geom_reader.finish()?;
        key_exc.finish()?;
        let key_bits = edge_cols[EDGE_KEY_DERIVED];
        let rev_bits = edge_cols[EDGE_REVERSED];
        let threads = if edge_count >= 100_000 {
            worker_count()
        } else {
            1
        };
        if threads > 1 {
            let chunk_size = edge_count.div_ceil(threads);
            std::thread::scope(|scope| {
                for (chunk_index, chunk) in keys.chunks_mut(chunk_size).enumerate() {
                    let base = chunk_index * chunk_size;
                    let len = chunk.len();
                    let from_slice = &from_keys[base..base + len];
                    let to_slice = &to_keys[base..base + len];
                    let way_slice = &way_id_list[base..base + len];
                    scope.spawn(move || {
                        for (j, key) in chunk.iter_mut().enumerate() {
                            let i = base + j;
                            if get_bit(key_bits, i) {
                                *key = derive_edge_key(
                                    way_slice[j],
                                    from_slice[j],
                                    to_slice[j],
                                    get_bit(rev_bits, i),
                                );
                            }
                        }
                    });
                }
            });
        } else {
            for i in 0..edge_count {
                if get_bit(key_bits, i) {
                    keys[i] = derive_edge_key(
                        way_id_list[i],
                        from_keys[i],
                        to_keys[i],
                        get_bit(rev_bits, i),
                    );
                }
            }
        }
        for i in 1..edge_count {
            if keys[i] <= keys[i - 1] {
                return Err(FormatError::new("unsorted or duplicate edge key"));
            }
        }
        edge_keys = keys;
        edge_from_keys = from_keys;
        edge_to_keys = to_keys;
        edge_way_ids = way_id_list;
        geom_first_from = first_from;
        geom_first_to = first_to;
        geom_first_rev = first_rev;
        csr = build_csr(node_keys.len(), edge_count, &from_idx, &to_idx);
    }

    // ---- Node payloads ----------------------------------------------------
    {
        validate_bitset(node_cols[5], node_count)?;
        let mut fallback = Cursor::new(node_cols[6]);
        let mut turns = Cursor::new(node_cols[7]);
        let mut raw_fallback = RawFallbackReader::new(node_cols[8], node_count)?;
        let density_col = node_cols[3];
        if density_col.len() != node_count {
            return Err(FormatError::new("node density column length mismatch"));
        }
        let mut flags_cur = Cursor::new(node_cols[4]);
        if node_count > node_cols[4].len() {
            return Err(FormatError::new("node flags column too short"));
        }
        for i in 0..node_count {
            let raw_fb = raw_fallback.is_fallback(i);
            let flags = flags_cur.var_u64()?;
            let flags =
                u32::try_from(flags).map_err(|_| FormatError::new("node flags out of range"))?;
            let derived = get_bit(node_cols[5], i);
            let (incoming, outgoing) = if derived {
                (
                    csr.in_edges[csr.in_offsets[i] as usize..csr.in_offsets[i + 1] as usize]
                        .iter()
                        .map(|&ei| edge_keys[ei as usize])
                        .collect::<Vec<u64>>(),
                    csr.out_edges[csr.out_offsets[i] as usize..csr.out_offsets[i + 1] as usize]
                        .iter()
                        .map(|&ei| edge_keys[ei as usize])
                        .collect::<Vec<u64>>(),
                )
            } else {
                (
                    decode_edge_list(&mut fallback, &edge_keys)?,
                    decode_edge_list(&mut fallback, &edge_keys)?,
                )
            };
            let turn_len = incoming
                .len()
                .checked_mul(outgoing.len())
                .and_then(|n| n.checked_mul(2))
                .ok_or_else(|| FormatError::new("node turn matrix length overflow"))?;
            let turn_matrix = turns.take(turn_len)?.to_vec();
            let node = NodeRecord {
                key: node_keys[i],
                lat_e7: node_lats[i],
                lon_e7: node_lons[i],
                density: density_col[i],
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
            records.push(RawRecord::new(RecordKind::Node, node.key, payload));
        }
        raw_fallback.finish()?;
        fallback.finish()?;
        turns.finish()?;
        flags_cur.finish()?;
    }

    // ---- Geometry ---------------------------------------------------------
    let geom_keys: Vec<u64>;
    let mut geometry_records: Vec<RawRecord> = Vec::new();
    {
        geometry_records.reserve(geom_count.min(1_000_000));
        validate_bitset(geom_cols[1], geom_count)?;
        validate_bitset(geom_cols[4], geom_count)?;
        let mut counts = Cursor::new(geom_cols[0]);
        let mut key_exc = Cursor::new(geom_cols[5]);
        let mut raw_fallback = RawFallbackReader::new(geom_cols[6], geom_count)?;
        let lat_len = geom_cols[2].len();
        let lon_len = geom_cols[3].len();
        let mut lat_cur = Cursor::new(geom_cols[2]);
        let mut lon_cur = Cursor::new(geom_cols[3]);
        if geom_count > geom_cols[0].len() {
            return Err(FormatError::new(
                "geometry count column shorter than records",
            ));
        }
        for i in 0..geom_count {
            let raw_fb = raw_fallback.is_fallback(i);
            let pc_u64 = counts.var_u64()?;
            let pc = usize::try_from(pc_u64)
                .map_err(|_| FormatError::new("geometry point count too large"))?;
            if pc > lat_len.saturating_add(2) || pc > lon_len.saturating_add(2) {
                return Err(FormatError::new("geometry point count exceeds payload"));
            }
            let derived = get_bit(geom_cols[1], i);
            let mut points = Vec::with_capacity(pc);
            if derived {
                if pc < 2 {
                    return Err(FormatError::new("derived geometry has too few points"));
                }
                let fi = geom_first_from[i];
                let ti = geom_first_to[i];
                if fi == NO_IDX
                    || ti == NO_IDX
                    || fi as usize >= node_count
                    || ti as usize >= node_count
                {
                    return Err(FormatError::new("derived geometry has no edge endpoint"));
                }
                let f = Point::new(node_lats[fi as usize], node_lons[fi as usize]);
                let t = Point::new(node_lats[ti as usize], node_lons[ti as usize]);
                let (start_pt, end_pt) = if geom_first_rev[i] != 0 {
                    (t, f)
                } else {
                    (f, t)
                };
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
            let key = if get_bit(geom_cols[4], i) {
                0
            } else {
                key_exc.u64()?
            };
            if raw_fb {
                payload = raw_fallback.next_payload()?;
            }
            geometry_records.push(RawRecord::new(RecordKind::Geometry, key, payload));
        }
        raw_fallback.finish()?;
        counts.finish()?;
        key_exc.finish()?;
        lat_cur.finish()?;
        lon_cur.finish()?;
        let key_bits = geom_cols[4];
        let threads = if geom_count >= 100_000 {
            worker_count()
        } else {
            1
        };
        if threads > 1 {
            let chunk_size = geom_count.div_ceil(threads);
            std::thread::scope(|scope| {
                for (chunk_index, chunk) in geometry_records.chunks_mut(chunk_size).enumerate() {
                    let base = chunk_index * chunk_size;
                    scope.spawn(move || {
                        for (j, rec) in chunk.iter_mut().enumerate() {
                            if get_bit(key_bits, base + j) {
                                rec.key = derive_content_key(b"geom", &rec.payload);
                            }
                        }
                    });
                }
            });
        } else {
            for (i, rec) in geometry_records.iter_mut().enumerate() {
                if get_bit(key_bits, i) {
                    rec.key = derive_content_key(b"geom", &rec.payload);
                }
            }
        }
        for i in 1..geometry_records.len() {
            if geometry_records[i].key <= geometry_records[i - 1].key {
                return Err(FormatError::new("unsorted or duplicate geometry key"));
            }
        }
        geom_keys = geometry_records.iter().map(|r| r.key).collect();
    }
    // ---- Edge payloads (pass 2 needs geometry keys) -----------------------
    {
        let mut geom_reader = SparseRefReader::new(
            edge_cols[EDGE_GEOM_MASK],
            edge_cols[EDGE_GEOM],
            edge_cols[EDGE_GEOM_ESC],
            &geom_keys,
            edge_count,
        )?;
        let mut name_reader = SparseRefReader::new(
            edge_cols[EDGE_NAME_MASK],
            edge_cols[EDGE_NAME],
            edge_cols[EDGE_NAME_ESC],
            &name_keys,
            edge_count,
        )?;
        let mut ref_reader = SparseRefReader::new(
            edge_cols[EDGE_REF_MASK],
            edge_cols[EDGE_REF],
            edge_cols[EDGE_REF_ESC],
            &name_keys,
            edge_count,
        )?;
        validate_bitset(edge_cols[EDGE_REVERSED], edge_count)?;
        for col in [
            EDGE_LIMIT,
            EDGE_GRADE,
            EDGE_CLASS,
            EDGE_USE,
            EDGE_SURFACE,
            EDGE_DENSITY,
        ] {
            if edge_cols[col].len() != edge_count {
                return Err(FormatError::new("edge attribute column length mismatch"));
            }
        }
        let mut speed_cur = Cursor::new(edge_cols[EDGE_SPEED]);
        let mut length_cur = Cursor::new(edge_cols[EDGE_LENGTH]);
        let mut flags_cur = Cursor::new(edge_cols[EDGE_FLAGS]);
        let lane_col = if legacy_edge_cols {
            &[][..]
        } else {
            edge_cols[EDGE_LANE_COUNT]
        };
        let name_consistency_col = if legacy_edge_cols {
            &[][..]
        } else {
            edge_cols[EDGE_NAME_CONSISTENCY]
        };
        if !legacy_edge_cols
            && (lane_col.len() != edge_count || name_consistency_col.len() != edge_count)
        {
            return Err(FormatError::new("edge metadata column length mismatch"));
        }
        let mut names_cur = Cursor::new(if legacy_edge_cols {
            &[][..]
        } else {
            edge_cols[EDGE_NAMES]
        });
        let fallback_col = if legacy_edge_cols {
            edge_cols[EDGE_LEGACY_COLS - 1]
        } else if has_llindex {
            edge_cols[EDGE_FALLBACK]
        } else {
            edge_cols[EDGE_PRE_LLINDEX_FALLBACK]
        };
        let mut llindex_cur = Cursor::new(if has_llindex {
            edge_cols[EDGE_LLINDEX]
        } else {
            &[]
        });
        let mut access_forward_cur = Cursor::new(edge_cols[EDGE_ACCESS_FORWARD]);
        let mut access_reverse_cur = Cursor::new(edge_cols[EDGE_ACCESS_REVERSE]);
        let mut raw_fallback = RawFallbackReader::new(fallback_col, edge_count)?;
        for i in 0..edge_count {
            let raw_fb = raw_fallback.is_fallback(i);
            let from_key = edge_from_keys[i];
            let to_key = edge_to_keys[i];
            let geom_key = match geom_reader.next()? {
                Some(r) => r.key(),
                None => 0,
            };
            let name_key = match name_reader.next()? {
                Some(r) => r.key(),
                None => 0,
            };
            let ref_key = match ref_reader.next()? {
                Some(r) => r.key(),
                None => 0,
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
            let lane_count = if legacy_edge_cols { 0 } else { lane_col[i] };
            let name_consistency = if legacy_edge_cols {
                0
            } else {
                name_consistency_col[i]
            };
            let names = if legacy_edge_cols {
                Vec::new()
            } else {
                let len_u64 = names_cur.var_u64()?;
                let len = usize::try_from(len_u64)
                    .map_err(|_| FormatError::new("edge name list too long"))?;
                if len > names_cur.remaining() {
                    return Err(FormatError::new("edge name list exceeds column"));
                }
                let mut names = Vec::with_capacity(len.min(1024));
                for _ in 0..len {
                    let code = names_cur.var_u64()?;
                    let is_route_number = code & 1 != 0;
                    let key = if code < 2 {
                        names_cur.var_u64()?
                    } else {
                        let idx = usize::try_from((code >> 1) - 1)
                            .map_err(|_| FormatError::new("edge name index out of range"))?;
                        *name_keys
                            .get(idx)
                            .ok_or_else(|| FormatError::new("edge name index out of range"))?
                    };
                    names.push(EdgeNameRef {
                        key,
                        is_route_number,
                    });
                }
                names
            };
            let edge = EdgeRecord {
                key: edge_keys[i],
                from: from_key,
                to: to_key,
                way_id: edge_way_ids[i],
                llindex,
                name_key,
                ref_key,
                names,
                lane_count,
                name_consistency,
                geom_key,
                speed_kph,
                speed_limit_kph: edge_cols[EDGE_LIMIT][i],
                length_m,
                grade_index: edge_cols[EDGE_GRADE][i],
                road_class: edge_cols[EDGE_CLASS][i],
                use_type: edge_cols[EDGE_USE][i],
                surface: edge_cols[EDGE_SURFACE][i],
                density: edge_cols[EDGE_DENSITY][i],
                flags,
                access_forward,
                access_reverse,
                geom_reversed: get_bit(edge_cols[EDGE_REVERSED], i),
            };
            let key = edge.key;
            let payload = if raw_fb {
                raw_fallback.next_payload()?
            } else {
                edge.encode()
            };
            records.push(RawRecord::new(RecordKind::Edge, key, payload));
        }
        raw_fallback.finish()?;
        if !legacy_edge_cols {
            names_cur.finish()?;
        }
        if has_llindex {
            llindex_cur.finish()?;
        }
        geom_reader.finish()?;
        name_reader.finish()?;
        ref_reader.finish()?;
        speed_cur.finish()?;
        length_cur.finish()?;
        flags_cur.finish()?;
        access_forward_cur.finish()?;
        access_reverse_cur.finish()?;
    }
    records.extend(geometry_records);

    // ---- Via restrictions -------------------------------------------------
    {
        let count = entries[4].count;
        let keys = decode_sorted_keys(via_cols[0], count)?;
        if via_cols[1].len() != count {
            return Err(FormatError::new("via kind column length mismatch"));
        }
        let mut lists = Cursor::new(via_cols[2]);
        let mut raw_fallback = RawFallbackReader::new(via_cols[3], count)?;
        for (i, &key) in keys.iter().enumerate() {
            let raw_fb = raw_fallback.is_fallback(i);
            let kind = via_cols[1][i];
            let from_edges = decode_edge_list(&mut lists, &edge_keys)?;
            let via_edges = decode_edge_list(&mut lists, &edge_keys)?;
            let to_edges = decode_edge_list(&mut lists, &edge_keys)?;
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
        raw_fallback.finish()?;
        lists.finish()?;
    }

    // ---- Spatial cells ----------------------------------------------------
    {
        let count = entries[5].count;
        let keys = decode_sorted_keys(spatial_cols[0], count)?;
        let mut lists = Cursor::new(spatial_cols[1]);
        let mut raw_fallback = RawFallbackReader::new(spatial_cols[2], count)?;
        for (i, &key) in keys.iter().enumerate() {
            let raw_fb = raw_fallback.is_fallback(i);
            let edges = decode_edge_list(&mut lists, &edge_keys)?;
            let rec = SpatialRecord { key, edges };
            let payload = if raw_fb {
                raw_fallback.next_payload()?
            } else {
                rec.encode()
            };
            records.push(RawRecord::new(RecordKind::Spatial, key, payload));
        }
        raw_fallback.finish()?;
        lists.finish()?;
    }

    // Canonical stream hash without cloning/re-sorting the records.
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
    let summary = PackSummary {
        root_hash,
        file_sha256: actual_hash,
        counts,
    };
    Ok((records, summary))
}
