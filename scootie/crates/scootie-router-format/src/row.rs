//! Row-major router record storage (`SCRROW1\0`) with an embedded record index.
//!
//! Each routing record is stored as one self-delimiting compact row. Rows are
//! sorted by `(kind, key)` and placed after a raw deterministic record index:
//!
//! ```text
//! 0     header (168 bytes)
//! 168   record index (`SCRIDX01`, raw varints, no compression)
//! ...   row bytes, concatenated in index order
//! ```
//!
//! Header fields (little-endian):
//! magic[8] `SCRROW1\0` | version u32 = 1 | flags u32 = 0 |
//! record_count u64 | index_offset u64 | index_len u64 |
//! rows_offset u64 | rows_len u64 | root_hash [32] | index_sha256 [32] |
//! counts: name,node,edge,geometry,via_restriction,spatial (6 * u64).
//!
//! Index entries are grouped by record kind (1..=6). For each kind:
//! count varint | first key u64 | key deltas varints |
//! content hashes (8-byte little-endian truncated SHA-256 of the row bytes) |
//! first offset varint | offset deltas varints (relative to `rows_offset`) |
//! row lengths varints. Entries carry key, content hash, offset, and length so
//! clients compare two indexes and range-fetch only changed target rows.
//!
//! Rows use the same derived-key rules as pack3 (name content key, ref key,
//! edge key, geometry content key) with explicit key exceptions and a raw
//! payload fallback. Rows never reference ranks or dense record indices.

use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::codec::RawRecord;
use crate::model::*;
use crate::pack::{PackSummary, RecordCounts};
use crate::pack3::{derive_content_key, derive_edge_key};
use crate::stream::{sha256_file, IndexFileWriter, StreamIndexIter};
use crate::FormatError;

pub const ROW_PACK_MAGIC: &[u8; 8] = b"SCRROW1\0";
pub const ROW_PACK_VERSION: u32 = 1;
pub const ROW_PACK_HEADER_LEN: usize = 168;
pub const RECORD_INDEX_MAGIC: &[u8; 8] = b"SCRIDX01";
pub const RECORD_INDEX_VERSION: u32 = 1;
const MAX_RECORD_LEN: usize = 64 * 1024 * 1024;
const MAX_INDEX_ENTRIES: usize = 1_000_000_000;

const KIND_MASK: u8 = 0x07;
const RAW_FLAG: u8 = 0x08;
const KEY_SHIFT: u8 = 4;
const KEY_MASK: u8 = 0x30;
const FULL_REFS_FLAG: u8 = 0x40;
const RESERVED_MASK: u8 = 0x80;
const LLINDEX_FLAG: u8 = RESERVED_MASK;
const STABLE_REF_MASK: u32 = 0x00ff_ffff;
const STABLE_REF_SENTINEL: u32 = 0x00ff_ffff;

fn stable_low(key: u64) -> u32 {
    (key as u32) & STABLE_REF_MASK
}

#[derive(Clone, Debug, Default)]
struct RefMapInner {
    keys: Vec<u64>,
    finalized: bool,
}

impl RefMapInner {
    fn finalize(&mut self) {
        if self.finalized {
            return;
        }
        self.keys
            .sort_unstable_by_key(|&key| (stable_low(key), key));
        self.keys.dedup();
        self.finalized = true;
    }
}

#[derive(Clone, Debug, Default)]
struct RefMap {
    inner: std::cell::RefCell<RefMapInner>,
}

impl RefMap {
    fn reserve(&mut self, additional: usize) {
        self.inner.get_mut().keys.reserve(additional);
    }

    fn insert(&mut self, key: u64) {
        let low = stable_low(key);
        if low == STABLE_REF_SENTINEL {
            return;
        }
        let inner = self.inner.get_mut();
        if !inner.finalized {
            inner.keys.push(key);
            return;
        }
        let target = (low, key);
        match inner
            .keys
            .binary_search_by(|&existing| (stable_low(existing), existing).cmp(&target))
        {
            Ok(_) => {}
            Err(pos) => inner.keys.insert(pos, key),
        }
    }

    fn with_final_keys<R>(&self, f: impl FnOnce(&[u64]) -> R) -> R {
        {
            let borrow = self.inner.borrow();
            if borrow.finalized {
                return f(&borrow.keys);
            }
        }
        self.inner.borrow_mut().finalize();
        let borrow = self.inner.borrow();
        f(&borrow.keys)
    }

    fn id_for(&self, key: u64) -> Option<u32> {
        let low = stable_low(key);
        if low == STABLE_REF_SENTINEL {
            return None;
        }
        self.with_final_keys(|keys| {
            let start = keys.partition_point(|&k| stable_low(k) < low);
            if start >= keys.len() || stable_low(keys[start]) != low {
                return None;
            }
            if start + 1 < keys.len() && stable_low(keys[start + 1]) == low {
                return None;
            }
            (keys[start] == key).then_some(low)
        })
    }

    fn resolve(&self, id: u32) -> Option<u64> {
        if id == STABLE_REF_SENTINEL {
            return None;
        }
        self.with_final_keys(|keys| {
            let start = keys.partition_point(|&k| stable_low(k) < id);
            if start >= keys.len() || stable_low(keys[start]) != id {
                return None;
            }
            if start + 1 < keys.len() && stable_low(keys[start + 1]) == id {
                return None;
            }
            Some(keys[start])
        })
    }
}

/// Stable 24-bit truncated reference context (pack3-style low bits with
/// collision escapes). Built from all target keys of each referenced kind.
#[derive(Clone, Debug, Default)]
pub struct RowRefContext {
    nodes: RefMap,
    edges: RefMap,
    names: RefMap,
    geoms: RefMap,
}

impl RowRefContext {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn reserve_for_counts(&mut self, counts: &RecordCounts) {
        let to_usize = |value: u64| usize::try_from(value).unwrap_or(usize::MAX / 16);
        self.nodes.reserve(to_usize(counts.node));
        self.edges.reserve(to_usize(counts.edge));
        self.names.reserve(to_usize(counts.name));
        self.geoms.reserve(to_usize(counts.geometry));
    }

    fn map_mut(&mut self, kind: RecordKind) -> Option<&mut RefMap> {
        match kind {
            RecordKind::Node => Some(&mut self.nodes),
            RecordKind::Edge => Some(&mut self.edges),
            RecordKind::Name => Some(&mut self.names),
            RecordKind::Geometry => Some(&mut self.geoms),
            RecordKind::ViaRestriction | RecordKind::Spatial => None,
        }
    }

    pub fn insert(&mut self, kind: RecordKind, key: u64) {
        if let Some(map) = self.map_mut(kind) {
            map.insert(key);
        }
    }

    pub fn from_keys(kind: RecordKind, keys: &[u64]) -> Self {
        let mut ctx = Self::new();
        if let Some(map) = ctx.map_mut(kind) {
            map.reserve(keys.len());
        }
        for &key in keys {
            ctx.insert(kind, key);
        }
        ctx
    }

    pub fn from_records(records: &[RawRecord]) -> Self {
        let mut ctx = Self::new();
        let mut counts = RecordCounts::default();
        for record in records {
            match record.kind {
                RecordKind::Name => counts.name += 1,
                RecordKind::Node => counts.node += 1,
                RecordKind::Edge => counts.edge += 1,
                RecordKind::Geometry => counts.geometry += 1,
                RecordKind::ViaRestriction => counts.via_restriction += 1,
                RecordKind::Spatial => counts.spatial += 1,
            }
        }
        ctx.reserve_for_counts(&counts);
        for record in records {
            ctx.insert(record.kind, record.key);
        }
        ctx
    }

    pub fn from_index_entries(entries: &[RowIndexEntry]) -> Self {
        let mut ctx = Self::new();
        let mut counts = RecordCounts::default();
        for entry in entries {
            match entry.kind {
                RecordKind::Name => counts.name += 1,
                RecordKind::Node => counts.node += 1,
                RecordKind::Edge => counts.edge += 1,
                RecordKind::Geometry => counts.geometry += 1,
                RecordKind::ViaRestriction => counts.via_restriction += 1,
                RecordKind::Spatial => counts.spatial += 1,
            }
        }
        ctx.reserve_for_counts(&counts);
        for entry in entries {
            ctx.insert(entry.kind, entry.key);
        }
        ctx
    }
}

/// True when a row carries full 64-bit references instead of stable 24-bit ids.
pub fn row_uses_full_refs(bytes: &[u8]) -> Result<bool, FormatError> {
    let header = *bytes.first().ok_or_else(|| FormatError::new("empty row"))?;
    if header & RESERVED_MASK != 0 && row_kind(bytes)? != RecordKind::Edge {
        return Err(FormatError::new("row header reserved bit is set"));
    }
    Ok(header & FULL_REFS_FLAG != 0)
}

fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn zigzag(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

fn unzigzag(value: u64) -> i64 {
    ((value >> 1) as i64) ^ -((value & 1) as i64)
}

fn pack_turn_cells(matrix: &[u8], cells: usize) -> Option<Vec<u8>> {
    if cells == 0 || matrix.len() != cells * 2 {
        return None;
    }
    for cell in 0..cells {
        if matrix[cell * 2 + 1] > 0x07 {
            return None;
        }
    }
    let total_bits = cells * 11;
    let mut out = vec![0u8; total_bits.div_ceil(8)];
    let mut bit_pos = 0usize;
    for cell in 0..cells {
        let value = u32::from(matrix[cell * 2]) | (u32::from(matrix[cell * 2 + 1]) << 8);
        for bit in 0..11 {
            if value & (1 << bit) != 0 {
                out[bit_pos >> 3] |= 1 << (bit_pos & 7);
            }
            bit_pos += 1;
        }
    }
    Some(out)
}

const ACCESS_PAIR_PALETTE: &[(u16, u16)] = &[
    (2031, 262),
    (1773, 0),
    (2027, 2027),
    (1773, 1773),
    (2047, 2047),
    (2031, 2027),
    (2027, 2031),
    (1769, 0),
    (1769, 1769),
    (2023, 258),
    (2027, 258),
    (1902, 1902),
    (878, 878),
    (2047, 258),
    (1967, 1967),
    (1959, 1959),
    (1894, 1894),
    (2023, 262),
    (1775, 1775),
    (1765, 1765),
    (774, 774),
    (1919, 1919),
    (2031, 358),
    (2031, 322),
    (2027, 262),
    (2031, 326),
    (2031, 1967),
    (1007, 1007),
    (1967, 2031),
    (1007, 258),
    (1935, 1935),
    (2047, 262),
    (2031, 354),
    (1902, 258),
    (2039, 2039),
    (1959, 258),
    (878, 258),
    (2031, 1999),
    (1999, 2031),
    (1785, 1785),
    (870, 870),
    (745, 745),
    (1661, 1661),
    (2043, 2043),
    (1765, 0),
    (2047, 358),
    (749, 0),
    (1935, 2031),
    (2031, 1935),
    (999, 999),
    (1927, 258),
    (1927, 1927),
    (2031, 294),
    (1815, 1815),
    (616, 0),
    (1761, 1761),
    (1771, 1771),
    (1903, 1903),
    (620, 620),
    (16, 16),
    (1911, 1911),
    (620, 0),
    (512, 512),
    (1773, 1769),
    (1769, 1773),
    (1761, 0),
    (2031, 290),
    (1789, 0),
    (870, 258),
    (1773, 4),
    (1919, 258),
];

fn unpack_turn_cells(data: &[u8], cells: usize) -> Result<Vec<u8>, FormatError> {
    let expected = (cells * 11).div_ceil(8);
    if data.len() != expected {
        return Err(FormatError::new("node packed turn matrix length mismatch"));
    }
    let mut out = vec![0u8; cells * 2];
    let mut bit_pos = 0usize;
    for cell in 0..cells {
        let mut value = 0u32;
        for bit in 0..11 {
            if data[bit_pos >> 3] & (1 << (bit_pos & 7)) != 0 {
                value |= 1 << bit;
            }
            bit_pos += 1;
        }
        out[cell * 2] = (value & 0xff) as u8;
        out[cell * 2 + 1] = ((value >> 8) & 0x07) as u8;
    }
    Ok(out)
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
            .ok_or_else(|| FormatError::new("row format length overflow"))?;
        if end > self.data.len() {
            return Err(FormatError::new("truncated row format data"));
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, FormatError> {
        Ok(self.take(1)?[0])
    }

    fn u64_le(&mut self) -> Result<u64, FormatError> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn i32_le(&mut self) -> Result<i32, FormatError> {
        let b = self.take(4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn varint(&mut self) -> Result<u64, FormatError> {
        let mut value = 0u64;
        let mut shift = 0u32;
        for i in 0..10 {
            let byte = self.u8()?;
            if i == 9 && byte > 1 {
                return Err(FormatError::new("varint overflow"));
            }
            if i > 0 && byte == 0 {
                return Err(FormatError::new("non-minimal varint"));
            }
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
            shift += 7;
        }
        Err(FormatError::new("varint too long"))
    }

    fn varint_i64(&mut self) -> Result<i64, FormatError> {
        Ok(unzigzag(self.varint()?))
    }

    fn finish(&self) -> Result<(), FormatError> {
        if self.pos == self.data.len() {
            Ok(())
        } else {
            Err(FormatError::new("trailing bytes in row format"))
        }
    }
}

fn put_fixed(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn write_explicit_key(kind: RecordKind, out: &mut Vec<u8>, key: u64) {
    match kind {
        RecordKind::Node | RecordKind::ViaRestriction | RecordKind::Spatial => put_varint(out, key),
        RecordKind::Name | RecordKind::Edge | RecordKind::Geometry => put_fixed(out, key),
    }
}

fn read_explicit_key(kind: RecordKind, c: &mut Cursor<'_>) -> Result<u64, FormatError> {
    match kind {
        RecordKind::Node | RecordKind::ViaRestriction | RecordKind::Spatial => c.varint(),
        RecordKind::Name | RecordKind::Edge | RecordKind::Geometry => c.u64_le(),
    }
}

fn write_stable_ref(out: &mut Vec<u8>, key: u64, map: &RefMap, full: bool) {
    if full {
        put_fixed(out, key);
        return;
    }
    match map.id_for(key) {
        Some(id) => {
            out.push(id as u8);
            out.push((id >> 8) as u8);
            out.push((id >> 16) as u8);
        }
        None => {
            out.push(0xff);
            out.push(0xff);
            out.push(0xff);
            put_fixed(out, key);
        }
    }
}

fn read_stable_ref(
    c: &mut Cursor<'_>,
    map: &RefMap,
    full: bool,
    what: &str,
) -> Result<u64, FormatError> {
    if full {
        return c.u64_le();
    }
    let b = c.take(3)?;
    let id = u32::from(b[0]) | (u32::from(b[1]) << 8) | (u32::from(b[2]) << 16);
    if id == STABLE_REF_SENTINEL {
        c.u64_le()
    } else {
        map.resolve(id)
            .ok_or_else(|| FormatError::new(format!("unresolved {what} stable reference")))
    }
}

fn put_edge_list(out: &mut Vec<u8>, keys: &[u64], map: &RefMap, full: bool) {
    put_varint(out, keys.len() as u64);
    for &key in keys {
        write_stable_ref(out, key, map, full);
    }
}

fn read_edge_list(c: &mut Cursor<'_>, map: &RefMap, full: bool) -> Result<Vec<u64>, FormatError> {
    let len = usize::try_from(c.varint()?).map_err(|_| FormatError::new("edge list too long"))?;
    let min = if full { 8 } else { 3 };
    if len > c.remaining() / min {
        return Err(FormatError::new("edge list exceeds row payload"));
    }
    let mut keys = Vec::with_capacity(len);
    for _ in 0..len {
        keys.push(read_stable_ref(c, map, full, "edge")?);
    }
    Ok(keys)
}

fn encode_raw_row(record: &RawRecord, full: bool) -> Vec<u8> {
    let mut out = vec![record.kind as u8 | RAW_FLAG | if full { FULL_REFS_FLAG } else { 0 }];
    write_explicit_key(record.kind, &mut out, record.key);
    put_varint(&mut out, record.payload.len() as u64);
    out.extend_from_slice(&record.payload);
    out
}

/// Encode one canonical routing record as a self-delimiting row using full
/// 64-bit references (standalone, no context required).
pub fn encode_row(record: &RawRecord) -> Result<Vec<u8>, FormatError> {
    encode_row_internal(record, &RowRefContext::default(), true)
}

/// Encode one canonical routing record with compact 24-bit stable references
/// resolved through `ctx` (the target record key set).
pub fn encode_row_with_context(
    record: &RawRecord,
    ctx: &RowRefContext,
) -> Result<Vec<u8>, FormatError> {
    encode_row_internal(record, ctx, false)
}

fn encode_row_internal(
    record: &RawRecord,
    ctx: &RowRefContext,
    full: bool,
) -> Result<Vec<u8>, FormatError> {
    let kind = record.kind;
    let ref_flag = if full { FULL_REFS_FLAG } else { 0 };
    match kind {
        RecordKind::Name => {
            let Some(name) = decode_canonical_name(record) else {
                return Ok(encode_raw_row(record, full));
            };
            let text = name.text.as_bytes();
            let state = if derive_content_key(b"name", text) == record.key {
                1u8
            } else if derive_content_key(b"ref", text) == record.key {
                2u8
            } else {
                0u8
            };
            let mut out = vec![kind as u8 | (state << KEY_SHIFT) | ref_flag];
            if state == 0 {
                write_explicit_key(kind, &mut out, record.key);
            }
            put_varint(&mut out, text.len() as u64);
            out.extend_from_slice(text);
            Ok(out)
        }
        RecordKind::Node => {
            let Some(node) = decode_canonical_node(record) else {
                return Ok(encode_raw_row(record, full));
            };
            let cells = node.incoming.len() * node.outgoing.len();
            let packed_turns = pack_turn_cells(&node.turn_matrix, cells);
            let turn_flag = if packed_turns.is_some() { 0x10 } else { 0 };
            let mut out = vec![kind as u8 | ref_flag | turn_flag];
            write_explicit_key(kind, &mut out, node.key);
            out.extend_from_slice(&node.lat_e7.to_le_bytes());
            out.extend_from_slice(&node.lon_e7.to_le_bytes());
            out.push(node.density);
            put_varint(&mut out, node.flags as u64);
            put_edge_list(&mut out, &node.incoming, &ctx.edges, full);
            put_edge_list(&mut out, &node.outgoing, &ctx.edges, full);
            match packed_turns {
                Some(packed) => out.extend_from_slice(&packed),
                None => out.extend_from_slice(&node.turn_matrix),
            }
            Ok(out)
        }
        RecordKind::Edge => {
            let Some(edge) = decode_canonical_edge(record) else {
                return Ok(encode_raw_row(record, full));
            };
            let derived =
                derive_edge_key(edge.way_id, edge.from, edge.to, edge.geom_reversed) == record.key;
            let state = u8::from(derived);
            let mut out = vec![
                kind as u8
                    | (state << KEY_SHIFT)
                    | ref_flag
                    | if edge.llindex != 0 { LLINDEX_FLAG } else { 0 },
            ];
            if state == 0 {
                write_explicit_key(kind, &mut out, record.key);
            }
            let mut presence = 0u8;
            if edge.name_key != NONE_KEY {
                presence |= 1;
            }
            if edge.ref_key != NONE_KEY {
                presence |= 2;
            }
            if edge.geom_key != NONE_KEY {
                presence |= 4;
            }
            if edge.geom_reversed {
                presence |= 8;
            }
            let small_compact = edge.grade_index <= 31
                && edge.road_class <= 7
                && edge.use_type <= 31
                && edge.surface <= 7;
            if !small_compact {
                presence |= 16;
            }
            let access_pair = (edge.access_forward, edge.access_reverse);
            let access_inline = match access_pair {
                (2031, 2031) => Some(0u8),
                (2031, 258) => Some(1u8),
                (2023, 2023) => Some(2u8),
                _ => None,
            };
            if access_pair != (0, 0) {
                presence |= 32;
                if let Some(state) = access_inline {
                    presence |= state << 6;
                } else {
                    presence |= 3 << 6;
                }
            }
            out.push(presence);
            write_stable_ref(&mut out, edge.from, &ctx.nodes, full);
            write_stable_ref(&mut out, edge.to, &ctx.nodes, full);
            put_varint(&mut out, edge.way_id);
            if presence & 1 != 0 {
                write_stable_ref(&mut out, edge.name_key, &ctx.names, full);
            }
            if presence & 2 != 0 {
                write_stable_ref(&mut out, edge.ref_key, &ctx.names, full);
            }
            if presence & 4 != 0 {
                write_stable_ref(&mut out, edge.geom_key, &ctx.geoms, full);
            }
            put_varint(&mut out, edge.speed_kph as u64);
            out.push(edge.speed_limit_kph);
            put_varint(&mut out, edge.length_m as u64);
            if small_compact {
                let packed = u32::from(edge.grade_index)
                    | (u32::from(edge.road_class) << 5)
                    | (u32::from(edge.use_type) << 8)
                    | (u32::from(edge.surface) << 13)
                    | (u32::from(edge.density) << 16);
                out.extend_from_slice(&packed.to_le_bytes()[..3]);
            } else {
                out.push(edge.grade_index);
                out.push(edge.road_class);
                out.push(edge.use_type);
                out.push(edge.surface);
                out.push(edge.density);
            }
            put_varint(&mut out, edge.flags as u64);
            if presence & 32 != 0 && access_inline.is_none() {
                if let Some(index) = ACCESS_PAIR_PALETTE
                    .iter()
                    .position(|&pair| pair == access_pair)
                {
                    out.push((index + 1) as u8);
                } else {
                    out.push(0);
                    put_varint(&mut out, edge.access_forward as u64);
                    put_varint(&mut out, edge.access_reverse as u64);
                }
            }
            if edge.llindex != 0 {
                put_varint(&mut out, edge.llindex as u64);
            }
            if edge.lane_count != 0 || edge.name_consistency != 0 || !edge.names.is_empty() {
                out.push(edge.lane_count);
                out.push(edge.name_consistency);
                put_varint(&mut out, edge.names.len() as u64);
                for name in &edge.names {
                    write_stable_ref(&mut out, name.key, &ctx.names, full);
                    out.push(u8::from(name.is_route_number));
                }
            }
            Ok(out)
        }
        RecordKind::Geometry => {
            let Some(geom) = decode_canonical_geometry(record) else {
                return Ok(encode_raw_row(record, full));
            };
            let derived = derive_content_key(b"geom", &record.payload) == record.key;
            let state = u8::from(derived);
            let mut out = vec![kind as u8 | (state << KEY_SHIFT) | ref_flag];
            if state == 0 {
                write_explicit_key(kind, &mut out, record.key);
            }
            put_varint(&mut out, geom.points.len() as u64);
            let mut prev_lat = 0i64;
            let mut prev_lon = 0i64;
            for (i, point) in geom.points.iter().enumerate() {
                let lat = point.lat_e7 as i64;
                let lon = point.lon_e7 as i64;
                if i == 0 {
                    out.extend_from_slice(&point.lat_e7.to_le_bytes());
                    out.extend_from_slice(&point.lon_e7.to_le_bytes());
                } else {
                    put_varint(&mut out, zigzag(lat - prev_lat));
                    put_varint(&mut out, zigzag(lon - prev_lon));
                }
                prev_lat = lat;
                prev_lon = lon;
            }
            Ok(out)
        }
        RecordKind::ViaRestriction => {
            let Some(via) = decode_canonical_via(record) else {
                return Ok(encode_raw_row(record, full));
            };
            let mut out = vec![kind as u8 | ref_flag];
            write_explicit_key(kind, &mut out, via.key);
            out.push(via.kind);
            put_edge_list(&mut out, &via.from_edges, &ctx.edges, full);
            put_edge_list(&mut out, &via.via_edges, &ctx.edges, full);
            put_edge_list(&mut out, &via.to_edges, &ctx.edges, full);
            Ok(out)
        }
        RecordKind::Spatial => {
            let Some(spatial) = decode_canonical_spatial(record) else {
                return Ok(encode_raw_row(record, full));
            };
            let mut out = vec![kind as u8 | ref_flag];
            write_explicit_key(kind, &mut out, spatial.key);
            put_edge_list(&mut out, &spatial.edges, &ctx.edges, full);
            Ok(out)
        }
    }
}

fn decode_canonical_name(record: &RawRecord) -> Option<NameRecord> {
    let name = NameRecord::decode(&record.payload).ok()?;
    (name.encode() == record.payload).then_some(name)
}

fn decode_canonical_node(record: &RawRecord) -> Option<NodeRecord> {
    let node = NodeRecord::decode(record.key, &record.payload).ok()?;
    (node.encode() == record.payload).then_some(node)
}

fn decode_canonical_edge(record: &RawRecord) -> Option<EdgeRecord> {
    let edge = EdgeRecord::decode(record.key, &record.payload).ok()?;
    (edge.encode() == record.payload).then_some(edge)
}

fn decode_canonical_geometry(record: &RawRecord) -> Option<GeometryRecord> {
    let geom = GeometryRecord::decode(&record.payload).ok()?;
    (geom.encode() == record.payload).then_some(geom)
}

fn decode_canonical_via(record: &RawRecord) -> Option<ViaRestrictionRecord> {
    let via = ViaRestrictionRecord::decode(record.key, &record.payload).ok()?;
    (via.encode() == record.payload).then_some(via)
}

fn decode_canonical_spatial(record: &RawRecord) -> Option<SpatialRecord> {
    let spatial = SpatialRecord::decode(record.key, &record.payload).ok()?;
    (spatial.encode() == record.payload).then_some(spatial)
}

/// Decode one row encoded with full references.
pub fn decode_row(bytes: &[u8]) -> Result<RawRecord, FormatError> {
    decode_row_with_context(bytes, &RowRefContext::default())
}

/// Decode one compact or full-reference row; compact stable references resolve
/// through `ctx` (the target record key set).
pub fn decode_row_with_context(
    bytes: &[u8],
    ctx: &RowRefContext,
) -> Result<RawRecord, FormatError> {
    let mut c = Cursor::new(bytes);
    let header = c.u8()?;
    let full = header & FULL_REFS_FLAG != 0;
    let kind = RecordKind::from_u8(header & KIND_MASK)
        .ok_or_else(|| FormatError::new("invalid row record kind"))?;
    if header & RESERVED_MASK != 0 && kind != RecordKind::Edge {
        return Err(FormatError::new("row header reserved bits are set"));
    }
    let has_llindex = header & LLINDEX_FLAG != 0;
    let raw = header & RAW_FLAG != 0;
    let state = (header & KEY_MASK) >> KEY_SHIFT;
    if raw {
        if state != 0 || has_llindex {
            return Err(FormatError::new("raw row has invalid key state"));
        }
        let key = read_explicit_key(kind, &mut c)?;
        let len = usize::try_from(c.varint()?)
            .map_err(|_| FormatError::new("raw row payload too long"))?;
        if len > MAX_RECORD_LEN || len > c.remaining() {
            return Err(FormatError::new("raw row payload exceeds row"));
        }
        let payload = c.take(len)?.to_vec();
        c.finish()?;
        return Ok(RawRecord::new(kind, key, payload));
    }
    match kind {
        RecordKind::Name => {
            if state > 2 {
                return Err(FormatError::new("invalid name key state"));
            }
            let explicit_key = if state == 0 {
                Some(read_explicit_key(kind, &mut c)?)
            } else {
                None
            };
            let len = usize::try_from(c.varint()?)
                .map_err(|_| FormatError::new("name length too long"))?;
            let text_bytes = c.take(len)?;
            let text = std::str::from_utf8(text_bytes)
                .map_err(|_| FormatError::new("invalid UTF-8 in name row"))?
                .to_string();
            c.finish()?;
            let key = match state {
                0 => explicit_key.expect("explicit key"),
                1 => derive_content_key(b"name", text_bytes),
                _ => derive_content_key(b"ref", text_bytes),
            };
            Ok(NameRecord { text }.raw(key))
        }
        RecordKind::Node => {
            if state > 1 {
                return Err(FormatError::new("node row has invalid key state"));
            }
            let turn_packed = state == 1;
            let key = read_explicit_key(kind, &mut c)?;
            let lat = c.i32_le()?;
            let lon = c.i32_le()?;
            let density = c.u8()?;
            let flags = u32::try_from(c.varint()?)
                .map_err(|_| FormatError::new("node flags out of range"))?;
            let incoming = read_edge_list(&mut c, &ctx.edges, full)?;
            let outgoing = read_edge_list(&mut c, &ctx.edges, full)?;
            let cells = incoming
                .len()
                .checked_mul(outgoing.len())
                .ok_or_else(|| FormatError::new("node turn matrix cell count overflow"))?;
            let expected = cells
                .checked_mul(2)
                .ok_or_else(|| FormatError::new("node turn matrix length overflow"))?;
            let turn_matrix = if turn_packed {
                let packed_len = (cells * 11).div_ceil(8);
                if packed_len > c.remaining() {
                    return Err(FormatError::new("node packed turn matrix truncated"));
                }
                unpack_turn_cells(c.take(packed_len)?, cells)?
            } else {
                if expected > c.remaining() {
                    return Err(FormatError::new("node turn matrix truncated"));
                }
                c.take(expected)?.to_vec()
            };
            c.finish()?;
            Ok(NodeRecord {
                key,
                lat_e7: lat,
                lon_e7: lon,
                density,
                flags,
                incoming,
                outgoing,
                turn_matrix,
            }
            .raw())
        }
        RecordKind::Edge => {
            if state > 1 {
                return Err(FormatError::new("invalid edge key state"));
            }
            let explicit_key = if state == 0 {
                Some(read_explicit_key(kind, &mut c)?)
            } else {
                None
            };
            let presence = c.u8()?;
            let from = read_stable_ref(&mut c, &ctx.nodes, full, "node")?;
            let to = read_stable_ref(&mut c, &ctx.nodes, full, "node")?;
            let way_id = c.varint()?;
            let name_key = if presence & 1 != 0 {
                read_stable_ref(&mut c, &ctx.names, full, "name")?
            } else {
                NONE_KEY
            };
            let ref_key = if presence & 2 != 0 {
                read_stable_ref(&mut c, &ctx.names, full, "name")?
            } else {
                NONE_KEY
            };
            let geom_key = if presence & 4 != 0 {
                read_stable_ref(&mut c, &ctx.geoms, full, "geometry")?
            } else {
                NONE_KEY
            };
            let geom_reversed = presence & 8 != 0;
            let speed_kph = u16::try_from(c.varint()?)
                .map_err(|_| FormatError::new("edge speed out of range"))?;
            let speed_limit_kph = c.u8()?;
            let length_m = u32::try_from(c.varint()?)
                .map_err(|_| FormatError::new("edge length out of range"))?;
            let (grade_index, road_class, use_type, surface, density) = if presence & 16 == 0 {
                let b = c.take(3)?;
                let packed = u32::from(b[0]) | (u32::from(b[1]) << 8) | (u32::from(b[2]) << 16);
                (
                    (packed & 0x1f) as u8,
                    ((packed >> 5) & 0x07) as u8,
                    ((packed >> 8) & 0x1f) as u8,
                    ((packed >> 13) & 0x07) as u8,
                    ((packed >> 16) & 0xff) as u8,
                )
            } else {
                (c.u8()?, c.u8()?, c.u8()?, c.u8()?, c.u8()?)
            };
            let flags = u32::try_from(c.varint()?)
                .map_err(|_| FormatError::new("edge flags out of range"))?;
            let (access_forward, access_reverse) = if presence & 32 == 0 {
                (0, 0)
            } else {
                match (presence >> 6) & 3 {
                    0 => (2031, 2031),
                    1 => (2031, 258),
                    2 => (2023, 2023),
                    _ => {
                        let code = c.u8()?;
                        if code == 0 {
                            (
                                u16::try_from(c.varint()?).map_err(|_| {
                                    FormatError::new("edge access_forward out of range")
                                })?,
                                u16::try_from(c.varint()?).map_err(|_| {
                                    FormatError::new("edge access_reverse out of range")
                                })?,
                            )
                        } else {
                            *ACCESS_PAIR_PALETTE
                                .get((code - 1) as usize)
                                .ok_or_else(|| {
                                    FormatError::new("edge access pair palette index out of range")
                                })?
                        }
                    }
                }
            };
            let llindex = if has_llindex {
                u32::try_from(c.varint()?)
                    .map_err(|_| FormatError::new("edge llindex out of range"))?
            } else {
                0
            };
            let (lane_count, name_consistency, names) = if c.remaining() == 0 {
                (0, 0, Vec::new())
            } else {
                let lane_count = c.u8()?;
                let name_consistency = c.u8()?;
                let count = usize::try_from(c.varint()?)
                    .map_err(|_| FormatError::new("edge name list too long"))?;
                if count > c.remaining() {
                    return Err(FormatError::new("edge name list exceeds row"));
                }
                let mut names = Vec::with_capacity(count);
                for _ in 0..count {
                    names.push(EdgeNameRef {
                        key: read_stable_ref(&mut c, &ctx.names, full, "name")?,
                        is_route_number: c.u8()? != 0,
                    });
                }
                (lane_count, name_consistency, names)
            };
            c.finish()?;
            let key = match state {
                0 => explicit_key.expect("explicit key"),
                _ => derive_edge_key(way_id, from, to, geom_reversed),
            };
            Ok(EdgeRecord {
                key,
                from,
                to,
                way_id,
                llindex,
                name_key,
                ref_key,
                names,
                lane_count,
                name_consistency,
                geom_key,
                speed_kph,
                speed_limit_kph,
                length_m,
                grade_index,
                road_class,
                use_type,
                surface,
                density,
                flags,
                access_forward,
                access_reverse,
                geom_reversed,
            }
            .raw())
        }
        RecordKind::Geometry => {
            if state > 1 {
                return Err(FormatError::new("invalid geometry key state"));
            }
            let explicit_key = if state == 0 {
                Some(read_explicit_key(kind, &mut c)?)
            } else {
                None
            };
            let count = usize::try_from(c.varint()?)
                .map_err(|_| FormatError::new("geometry point count too long"))?;
            if count > c.remaining() / 2 {
                return Err(FormatError::new("geometry point count exceeds row"));
            }
            let mut points = Vec::with_capacity(count);
            let mut prev_lat = 0i64;
            let mut prev_lon = 0i64;
            for i in 0..count {
                let (lat, lon) = if i == 0 {
                    (c.i32_le()?, c.i32_le()?)
                } else {
                    let raw_lat = c.varint_i64()?;
                    let raw_lon = c.varint_i64()?;
                    let lat = prev_lat
                        .checked_add(raw_lat)
                        .ok_or_else(|| FormatError::new("geometry latitude overflow"))?;
                    let lon = prev_lon
                        .checked_add(raw_lon)
                        .ok_or_else(|| FormatError::new("geometry longitude overflow"))?;
                    (
                        decode_coord(lat, "geometry latitude")?,
                        decode_coord(lon, "geometry longitude")?,
                    )
                };
                prev_lat = lat as i64;
                prev_lon = lon as i64;
                points.push(Point::new(lat, lon));
            }
            c.finish()?;
            let geom = GeometryRecord { points };
            let payload = geom.encode();
            let key = match state {
                0 => explicit_key.expect("explicit key"),
                _ => derive_content_key(b"geom", &payload),
            };
            Ok(RawRecord::new(RecordKind::Geometry, key, payload))
        }
        RecordKind::ViaRestriction => {
            if state != 0 {
                return Err(FormatError::new(
                    "via restriction row has invalid key state",
                ));
            }
            let key = read_explicit_key(kind, &mut c)?;
            let kind_byte = c.u8()?;
            let from_edges = read_edge_list(&mut c, &ctx.edges, full)?;
            let via_edges = read_edge_list(&mut c, &ctx.edges, full)?;
            let to_edges = read_edge_list(&mut c, &ctx.edges, full)?;
            c.finish()?;
            Ok(ViaRestrictionRecord {
                key,
                kind: kind_byte,
                from_edges,
                via_edges,
                to_edges,
            }
            .raw())
        }
        RecordKind::Spatial => {
            if state != 0 {
                return Err(FormatError::new("spatial row has invalid key state"));
            }
            let key = read_explicit_key(kind, &mut c)?;
            let edges = read_edge_list(&mut c, &ctx.edges, full)?;
            c.finish()?;
            Ok(SpatialRecord { key, edges }.raw())
        }
    }
}

fn decode_coord(value: i64, what: &str) -> Result<i32, FormatError> {
    i32::try_from(value).map_err(|_| FormatError::new(format!("{what} out of range")))
}

/// Parse the record kind byte of a row without decoding payload fields.
pub fn row_kind(bytes: &[u8]) -> Result<RecordKind, FormatError> {
    let header = *bytes.first().ok_or_else(|| FormatError::new("empty row"))?;
    let kind = RecordKind::from_u8(header & KIND_MASK)
        .ok_or_else(|| FormatError::new("invalid row record kind"))?;
    if header & RESERVED_MASK != 0 && kind != RecordKind::Edge {
        return Err(FormatError::new("row header reserved bits are set"));
    }
    Ok(kind)
}

/// Derive only the stable record key of a row. Edge keys with derived state
/// resolve `from`/`to` through `node_ctx`; name/geometry keys are decoded from
/// their self-contained payload. Used to rebuild a target key context for
/// compact patch row decoding.
pub fn decode_row_key(
    bytes: &[u8],
    node_ctx: &RowRefContext,
) -> Result<(RecordKind, u64), FormatError> {
    let mut c = Cursor::new(bytes);
    let header = c.u8()?;
    let kind = RecordKind::from_u8(header & KIND_MASK)
        .ok_or_else(|| FormatError::new("invalid row record kind"))?;
    if header & RESERVED_MASK != 0 && kind != RecordKind::Edge {
        return Err(FormatError::new("row header reserved bits are set"));
    }
    let full = header & FULL_REFS_FLAG != 0;
    let raw = header & RAW_FLAG != 0;
    let state = (header & KEY_MASK) >> KEY_SHIFT;
    if raw {
        if state != 0 || header & LLINDEX_FLAG != 0 {
            return Err(FormatError::new("raw row has invalid key state"));
        }
        return Ok((kind, read_explicit_key(kind, &mut c)?));
    }
    match kind {
        RecordKind::Node => {
            if state > 1 {
                return Err(FormatError::new("row has invalid key state"));
            }
            Ok((kind, read_explicit_key(kind, &mut c)?))
        }
        RecordKind::ViaRestriction | RecordKind::Spatial => {
            if state != 0 {
                return Err(FormatError::new("row has invalid key state"));
            }
            Ok((kind, read_explicit_key(kind, &mut c)?))
        }
        RecordKind::Name | RecordKind::Geometry => {
            let record = decode_row_with_context(bytes, &RowRefContext::default())?;
            Ok((record.kind, record.key))
        }
        RecordKind::Edge => {
            if state > 1 {
                return Err(FormatError::new("invalid edge key state"));
            }
            if state == 0 {
                return Ok((kind, read_explicit_key(kind, &mut c)?));
            }
            let presence = c.u8()?;
            let from = read_stable_ref(&mut c, &node_ctx.nodes, full, "node")?;
            let to = read_stable_ref(&mut c, &node_ctx.nodes, full, "node")?;
            let way_id = c.varint()?;
            let geom_reversed = presence & 8 != 0;
            Ok((kind, derive_edge_key(way_id, from, to, geom_reversed)))
        }
    }
}

/// Content hash stored in the record index: first 8 bytes of SHA-256 of row bytes.
pub fn row_content_hash(row: &[u8]) -> u64 {
    let digest = Sha256::digest(row);
    u64::from_le_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ])
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowIndexEntry {
    pub kind: RecordKind,
    pub key: u64,
    pub content_hash: u64,
    /// Offset relative to the row data start (`rows_offset` in the header).
    pub offset: u64,
    pub len: u32,
}

/// Encode the deterministic record index table.
pub fn encode_record_index(entries: &[RowIndexEntry]) -> Result<Vec<u8>, FormatError> {
    if entries.len() > MAX_INDEX_ENTRIES {
        return Err(FormatError::new("too many record index entries"));
    }
    let mut previous: Option<(u8, u64)> = None;
    for entry in entries {
        let order = (entry.kind as u8, entry.key);
        if let Some(prev) = previous {
            if order == prev {
                return Err(FormatError::new("duplicate record index entry"));
            }
            if order < prev {
                return Err(FormatError::new("record index entries are not sorted"));
            }
        }
        previous = Some(order);
        if entry.len == 0 || entry.len as usize > MAX_RECORD_LEN {
            return Err(FormatError::new("record index entry has invalid length"));
        }
    }
    let mut out = Vec::new();
    out.extend_from_slice(RECORD_INDEX_MAGIC);
    out.extend_from_slice(&RECORD_INDEX_VERSION.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    let mut pos = 0usize;
    for kind in RecordKind::ALL {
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
                .ok_or_else(|| FormatError::new("record index keys are not unique/sorted"))?;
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
                .ok_or_else(|| FormatError::new("record index offsets are not monotonic"))?;
            put_varint(&mut out, delta);
            prev_offset = entry.offset;
        }
        for entry in group {
            put_varint(&mut out, entry.len as u64);
        }
    }
    Ok(out)
}

/// Decode and validate a deterministic record index table.
pub fn decode_record_index(bytes: &[u8]) -> Result<Vec<RowIndexEntry>, FormatError> {
    let mut c = Cursor::new(bytes);
    if c.take(8)? != RECORD_INDEX_MAGIC {
        return Err(FormatError::new("invalid record index magic"));
    }
    let version = u32::from_le_bytes(
        c.take(4)?
            .try_into()
            .map_err(|_| FormatError::new("record index version truncated"))?,
    );
    if version != RECORD_INDEX_VERSION {
        return Err(FormatError::new("unsupported record index version"));
    }
    let flags = u32::from_le_bytes(
        c.take(4)?
            .try_into()
            .map_err(|_| FormatError::new("record index flags truncated"))?,
    );
    if flags != 0 {
        return Err(FormatError::new("record index flags must be zero"));
    }
    let total = c.u64_le()?;
    if total > MAX_INDEX_ENTRIES as u64 {
        return Err(FormatError::new("too many record index entries"));
    }
    let mut entries = Vec::with_capacity((total as usize).min(1024));
    let mut counted = 0u64;
    for kind in RecordKind::ALL {
        let count = usize::try_from(c.varint()?)
            .map_err(|_| FormatError::new("record index kind count too long"))?;
        if count > MAX_INDEX_ENTRIES {
            return Err(FormatError::new("too many record index entries in kind"));
        }
        if count == 0 {
            continue;
        }
        let min_bytes = 7u64
            .checked_add(
                (count as u64)
                    .checked_mul(11)
                    .ok_or_else(|| FormatError::new("record index entry count overflow"))?,
            )
            .ok_or_else(|| FormatError::new("record index entry count overflow"))?;
        if min_bytes > c.remaining() as u64 {
            return Err(FormatError::new("record index kind count exceeds table"));
        }
        let mut keys = Vec::with_capacity(count);
        let first = c.u64_le()?;
        keys.push(first);
        let mut prev = first;
        for _ in 1..count {
            let delta = c.varint()?;
            if delta == 0 {
                return Err(FormatError::new("duplicate record index key"));
            }
            prev = prev
                .checked_add(delta)
                .ok_or_else(|| FormatError::new("record index key overflow"))?;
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
                return Err(FormatError::new("duplicate record index row offset"));
            }
            prev_offset = prev_offset
                .checked_add(delta)
                .ok_or_else(|| FormatError::new("record index offset overflow"))?;
            offsets.push(prev_offset);
        }
        for i in 0..count {
            let len = usize::try_from(c.varint()?)
                .map_err(|_| FormatError::new("record index row length too long"))?;
            if len == 0 || len > MAX_RECORD_LEN {
                return Err(FormatError::new("record index row length out of range"));
            }
            offsets[i]
                .checked_add(len as u64)
                .ok_or_else(|| FormatError::new("record index row extent overflow"))?;
            entries.push(RowIndexEntry {
                kind,
                key: keys[i],
                content_hash: hashes[i],
                offset: offsets[i],
                len: len as u32,
            });
        }
        counted = counted
            .checked_add(count as u64)
            .ok_or_else(|| FormatError::new("record index entry count overflow"))?;
    }
    if counted != total {
        return Err(FormatError::new("record index entry count mismatch"));
    }
    c.finish()?;
    Ok(entries)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowPackHeader {
    pub record_count: u64,
    pub index_offset: u64,
    pub index_len: u64,
    pub rows_offset: u64,
    pub rows_len: u64,
    pub root_hash: [u8; 32],
    pub index_sha256: [u8; 32],
    pub counts: RecordCounts,
}

impl RowPackHeader {
    fn encode(&self) -> [u8; ROW_PACK_HEADER_LEN] {
        let mut out = Vec::with_capacity(ROW_PACK_HEADER_LEN);
        out.extend_from_slice(ROW_PACK_MAGIC);
        out.extend_from_slice(&ROW_PACK_VERSION.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&self.record_count.to_le_bytes());
        out.extend_from_slice(&self.index_offset.to_le_bytes());
        out.extend_from_slice(&self.index_len.to_le_bytes());
        out.extend_from_slice(&self.rows_offset.to_le_bytes());
        out.extend_from_slice(&self.rows_len.to_le_bytes());
        out.extend_from_slice(&self.root_hash);
        out.extend_from_slice(&self.index_sha256);
        for value in [
            self.counts.name,
            self.counts.node,
            self.counts.edge,
            self.counts.geometry,
            self.counts.via_restriction,
            self.counts.spatial,
        ] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        debug_assert_eq!(out.len(), ROW_PACK_HEADER_LEN);
        out.try_into().expect("header length")
    }
}

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

/// Parse the fixed row pack header and validate its internal layout fields.
pub fn parse_row_pack_header(data: &[u8]) -> Result<RowPackHeader, FormatError> {
    if data.len() < ROW_PACK_HEADER_LEN {
        return Err(FormatError::new("truncated row pack header"));
    }
    let mut c = Cursor::new(&data[..ROW_PACK_HEADER_LEN]);
    if c.take(8)? != ROW_PACK_MAGIC {
        return Err(FormatError::new("invalid row pack magic"));
    }
    let version = u32::from_le_bytes(
        c.take(4)?
            .try_into()
            .map_err(|_| FormatError::new("row pack version truncated"))?,
    );
    if version != ROW_PACK_VERSION {
        return Err(FormatError::new("unsupported row pack version"));
    }
    let flags = u32::from_le_bytes(
        c.take(4)?
            .try_into()
            .map_err(|_| FormatError::new("row pack flags truncated"))?,
    );
    if flags != 0 {
        return Err(FormatError::new("row pack flags must be zero"));
    }
    let record_count = c.u64_le()?;
    let index_offset = c.u64_le()?;
    let index_len = c.u64_le()?;
    let rows_offset = c.u64_le()?;
    let rows_len = c.u64_le()?;
    let root_hash: [u8; 32] = c.take(32)?.try_into().expect("root length");
    let index_sha256: [u8; 32] = c.take(32)?.try_into().expect("index hash length");
    let counts = RecordCounts {
        name: c.u64_le()?,
        node: c.u64_le()?,
        edge: c.u64_le()?,
        geometry: c.u64_le()?,
        via_restriction: c.u64_le()?,
        spatial: c.u64_le()?,
    };
    if index_offset != ROW_PACK_HEADER_LEN as u64 {
        return Err(FormatError::new("row pack index offset mismatch"));
    }
    let expected_rows_offset = index_offset
        .checked_add(index_len)
        .ok_or_else(|| FormatError::new("row pack index extent overflow"))?;
    if rows_offset != expected_rows_offset {
        return Err(FormatError::new("row pack rows offset mismatch"));
    }
    rows_offset
        .checked_add(rows_len)
        .ok_or_else(|| FormatError::new("row pack rows extent overflow"))?;
    let count_sum = counts
        .name
        .checked_add(counts.node)
        .and_then(|v| v.checked_add(counts.edge))
        .and_then(|v| v.checked_add(counts.geometry))
        .and_then(|v| v.checked_add(counts.via_restriction))
        .and_then(|v| v.checked_add(counts.spatial))
        .ok_or_else(|| FormatError::new("row pack record count overflow"))?;
    if count_sum != record_count {
        return Err(FormatError::new("row pack record count mismatch"));
    }
    if record_count > MAX_INDEX_ENTRIES as u64 {
        return Err(FormatError::new("too many rows in row pack"));
    }
    Ok(RowPackHeader {
        record_count,
        index_offset,
        index_len,
        rows_offset,
        rows_len,
        root_hash,
        index_sha256,
        counts,
    })
}

/// Encode a complete deterministic row pack (header, index, rows).
pub fn encode_row_pack(records: &[RawRecord]) -> Result<Vec<u8>, FormatError> {
    let mut sorted = records.to_vec();
    crate::pack::sort_records(&mut sorted);
    for pair in sorted.windows(2) {
        if pair[0].kind == pair[1].kind && pair[0].key == pair[1].key {
            return Err(FormatError::new(format!(
                "duplicate record kind={} key={}",
                pair[0].kind as u8, pair[0].key
            )));
        }
    }
    let ref_ctx = RowRefContext::from_records(&sorted);
    let mut root_hasher = Sha256::new();
    let mut counts = RecordCounts::default();
    let mut rows = Vec::new();
    let mut entries = Vec::with_capacity(sorted.len());
    for record in &sorted {
        let row = encode_row_with_context(record, &ref_ctx)?;
        let offset = rows.len() as u64;
        let len = u32::try_from(row.len()).map_err(|_| FormatError::new("row too long"))?;
        if row.len() > MAX_RECORD_LEN {
            return Err(FormatError::new("row exceeds maximum record length"));
        }
        let content_hash = row_content_hash(&row);
        entries.push(RowIndexEntry {
            kind: record.kind,
            key: record.key,
            content_hash,
            offset,
            len,
        });
        rows.extend_from_slice(&row);
        root_hasher.update([record.kind as u8]);
        root_hasher.update(record.key.to_le_bytes());
        root_hasher.update((record.payload.len() as u32).to_le_bytes());
        root_hasher.update(&record.payload);
        match record.kind {
            RecordKind::Name => counts.name += 1,
            RecordKind::Node => counts.node += 1,
            RecordKind::Edge => counts.edge += 1,
            RecordKind::Geometry => counts.geometry += 1,
            RecordKind::ViaRestriction => counts.via_restriction += 1,
            RecordKind::Spatial => counts.spatial += 1,
        }
    }
    let index = encode_record_index(&entries)?;
    let index_len = index.len() as u64;
    let rows_offset = (ROW_PACK_HEADER_LEN as u64)
        .checked_add(index_len)
        .ok_or_else(|| FormatError::new("row pack index extent overflow"))?;
    let header = RowPackHeader {
        record_count: sorted.len() as u64,
        index_offset: ROW_PACK_HEADER_LEN as u64,
        index_len,
        rows_offset,
        rows_len: rows.len() as u64,
        root_hash: root_hasher.finalize().into(),
        index_sha256: sha256(&index),
        counts,
    };
    let mut out = Vec::with_capacity(ROW_PACK_HEADER_LEN + index.len() + rows.len());
    out.extend_from_slice(&header.encode());
    out.extend_from_slice(&index);
    out.extend_from_slice(&rows);
    Ok(out)
}

fn verify_full_layout(data: &[u8], header: &RowPackHeader) -> Result<(), FormatError> {
    let expected_len = header
        .rows_offset
        .checked_add(header.rows_len)
        .ok_or_else(|| FormatError::new("row pack length overflow"))?;
    if data.len() as u64 != expected_len {
        return Err(FormatError::new("row pack length mismatch"));
    }
    Ok(())
}

/// Summary of a row pack using the existing `PackSummary` root convention.
pub fn row_pack_summary(data: &[u8]) -> Result<PackSummary, FormatError> {
    let header = parse_row_pack_header(data)?;
    verify_full_layout(data, &header)?;
    Ok(PackSummary {
        root_hash: header.root_hash,
        file_sha256: sha256(data),
        counts: header.counts,
    })
}

/// Decode and verify the embedded record index of a row pack.
pub fn row_pack_index(data: &[u8]) -> Result<Vec<RowIndexEntry>, FormatError> {
    let header = parse_row_pack_header(data)?;
    verify_full_layout(data, &header)?;
    decode_row_pack_index_with_header(data, &header)
}

fn decode_row_pack_index_with_header(
    data: &[u8],
    header: &RowPackHeader,
) -> Result<Vec<RowIndexEntry>, FormatError> {
    let index_end = (header.index_offset as usize)
        .checked_add(header.index_len as usize)
        .ok_or_else(|| FormatError::new("row pack index extent overflow"))?;
    let index_bytes = data
        .get(header.index_offset as usize..index_end)
        .ok_or_else(|| FormatError::new("row pack index exceeds file"))?;
    if sha256(index_bytes) != header.index_sha256 {
        return Err(FormatError::new("row pack index checksum mismatch"));
    }
    let entries = decode_record_index(index_bytes)?;
    if entries.len() as u64 != header.record_count {
        return Err(FormatError::new("row pack index entry count mismatch"));
    }
    let mut counts = RecordCounts::default();
    for entry in &entries {
        match entry.kind {
            RecordKind::Name => counts.name += 1,
            RecordKind::Node => counts.node += 1,
            RecordKind::Edge => counts.edge += 1,
            RecordKind::Geometry => counts.geometry += 1,
            RecordKind::ViaRestriction => counts.via_restriction += 1,
            RecordKind::Spatial => counts.spatial += 1,
        }
    }
    if counts != header.counts {
        return Err(FormatError::new("row pack index counts mismatch header"));
    }
    let mut expected_offset = 0u64;
    for entry in &entries {
        if entry.offset != expected_offset {
            return Err(FormatError::new("row pack row offsets are not contiguous"));
        }
        expected_offset = expected_offset
            .checked_add(entry.len as u64)
            .ok_or_else(|| FormatError::new("row pack row extent overflow"))?;
    }
    if expected_offset != header.rows_len {
        return Err(FormatError::new("row pack rows length mismatch index"));
    }
    Ok(entries)
}

/// Return the raw row bytes referenced by an index entry from a row pack.
pub fn row_pack_row_bytes<'a>(
    data: &'a [u8],
    header: &RowPackHeader,
    entry: &RowIndexEntry,
) -> Result<&'a [u8], FormatError> {
    let start = header
        .rows_offset
        .checked_add(entry.offset)
        .ok_or_else(|| FormatError::new("row offset overflow"))?;
    let end = start
        .checked_add(entry.len as u64)
        .ok_or_else(|| FormatError::new("row extent overflow"))?;
    if end > header.rows_offset + header.rows_len {
        return Err(FormatError::new("row entry exceeds rows section"));
    }
    data.get(start as usize..end as usize)
        .ok_or_else(|| FormatError::new("row range exceeds row pack"))
}

/// Decode and verify a complete row pack.
pub fn decode_row_pack(data: &[u8]) -> Result<(Vec<RawRecord>, PackSummary), FormatError> {
    let header = parse_row_pack_header(data)?;
    verify_full_layout(data, &header)?;
    let entries = decode_row_pack_index_with_header(data, &header)?;
    let ref_ctx = RowRefContext::from_index_entries(&entries);
    let mut records = Vec::with_capacity(entries.len());
    let mut hasher = Sha256::new();
    let mut counts = RecordCounts::default();
    for entry in &entries {
        let row_bytes = row_pack_row_bytes(data, &header, entry)?;
        if row_content_hash(row_bytes) != entry.content_hash {
            return Err(FormatError::new("row content hash mismatch"));
        }
        let record = decode_row_with_context(row_bytes, &ref_ctx)?;
        if record.kind != entry.kind || record.key != entry.key {
            return Err(FormatError::new("row kind/key mismatch index"));
        }
        if let Some(prev) = records.last() {
            let prev: &RawRecord = prev;
            if (prev.kind as u8, prev.key) >= (record.kind as u8, record.key) {
                return Err(FormatError::new("row order is not strictly sorted"));
            }
        }
        hasher.update([record.kind as u8]);
        hasher.update(record.key.to_le_bytes());
        hasher.update((record.payload.len() as u32).to_le_bytes());
        hasher.update(&record.payload);
        match record.kind {
            RecordKind::Name => counts.name += 1,
            RecordKind::Node => counts.node += 1,
            RecordKind::Edge => counts.edge += 1,
            RecordKind::Geometry => counts.geometry += 1,
            RecordKind::ViaRestriction => counts.via_restriction += 1,
            RecordKind::Spatial => counts.spatial += 1,
        }
        records.push(record);
    }
    let root: [u8; 32] = hasher.finalize().into();
    if root != header.root_hash {
        return Err(FormatError::new("row pack root hash mismatch"));
    }
    if counts != header.counts {
        return Err(FormatError::new("row pack decoded counts mismatch"));
    }
    Ok((
        records,
        PackSummary {
            root_hash: root,
            file_sha256: sha256(data),
            counts,
        },
    ))
}

/// Write a row pack file.
pub fn write_row_pack(
    path: &std::path::Path,
    records: &[RawRecord],
) -> Result<PackSummary, FormatError> {
    let bytes = encode_row_pack(records)?;
    let summary = row_pack_summary(&bytes)?;
    let mut file = std::fs::File::create(path)
        .map_err(|e| FormatError::new(format!("create row pack {}: {e}", path.display())))?;
    file.write_all(&bytes)
        .map_err(|e| FormatError::new(format!("write row pack {}: {e}", path.display())))?;
    Ok(summary)
}

pub(crate) struct RowPackRowIter<'a> {
    data: &'a [u8],
    header: RowPackHeader,
    iter: StreamIndexIter<'a>,
    pub(crate) seen: u64,
    counts: RecordCounts,
    finished: bool,
}

impl<'a> RowPackRowIter<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Result<Self, FormatError> {
        let header = parse_row_pack_header(data)?;
        verify_full_layout(data, &header)?;
        let index_start = header.index_offset as usize;
        let index_end = index_start
            .checked_add(header.index_len as usize)
            .ok_or_else(|| FormatError::new("row pack index extent overflow"))?;
        let index_bytes = data
            .get(index_start..index_end)
            .ok_or_else(|| FormatError::new("row pack index exceeds file"))?;
        if sha256(index_bytes) != header.index_sha256 {
            return Err(FormatError::new("row pack index checksum mismatch"));
        }
        let iter = StreamIndexIter::new(
            index_bytes,
            RECORD_INDEX_MAGIC,
            RECORD_INDEX_VERSION,
            &[1, 2, 3, 4, 5, 6],
            header.rows_len,
        )?;
        Ok(Self {
            data,
            header,
            iter,
            seen: 0,
            counts: RecordCounts::default(),
            finished: false,
        })
    }

    pub(crate) fn header(&self) -> &RowPackHeader {
        &self.header
    }

    pub(crate) fn next(&mut self) -> Result<Option<(RowIndexEntry, &'a [u8])>, FormatError> {
        if self.finished {
            return Ok(None);
        }
        let Some(entry) = self.iter.next()? else {
            self.finished = true;
            if self.seen != self.header.record_count {
                return Err(FormatError::new("row pack index entry count mismatch"));
            }
            if self.counts != self.header.counts {
                return Err(FormatError::new("row pack index counts mismatch header"));
            }
            return Ok(None);
        };
        let kind = RecordKind::from_u8(entry.kind)
            .ok_or_else(|| FormatError::new("row index kind out of range"))?;
        let start = self
            .header
            .rows_offset
            .checked_add(entry.offset)
            .ok_or_else(|| FormatError::new("row offset overflow"))?;
        let end = start
            .checked_add(entry.len as u64)
            .ok_or_else(|| FormatError::new("row extent overflow"))?;
        let row = self
            .data
            .get(start as usize..end as usize)
            .ok_or_else(|| FormatError::new("row entry exceeds rows section"))?;
        match kind {
            RecordKind::Name => self.counts.name += 1,
            RecordKind::Node => self.counts.node += 1,
            RecordKind::Edge => self.counts.edge += 1,
            RecordKind::Geometry => self.counts.geometry += 1,
            RecordKind::ViaRestriction => self.counts.via_restriction += 1,
            RecordKind::Spatial => self.counts.spatial += 1,
        }
        self.seen += 1;
        Ok(Some((
            RowIndexEntry {
                kind,
                key: entry.key,
                content_hash: entry.content_hash,
                offset: entry.offset,
                len: entry.len,
            },
            row,
        )))
    }
}

fn feed_root_hasher(hasher: &mut Sha256, record: &RawRecord) -> Result<(), FormatError> {
    let len = u32::try_from(record.payload.len())
        .map_err(|_| FormatError::new("record payload too long"))?;
    hasher.update([record.kind as u8]);
    hasher.update(record.key.to_le_bytes());
    hasher.update(len.to_le_bytes());
    hasher.update(&record.payload);
    Ok(())
}

/// Result of streaming verification (and optional copy) of a row pack.
#[derive(Clone, Debug)]
pub struct VerifiedRowPack {
    pub header: RowPackHeader,
    pub summary: PackSummary,
    pub bucket_roots: Vec<Vec<String>>,
}

/// Stream a row pack from `reader` into `writer`, verifying every row without
/// materializing the complete record set. Returns the canonical summary and
/// bucket roots needed for the installed router manifest.
pub fn verify_and_copy_row_pack<R: Read + Seek, W: Write>(
    reader: &mut R,
    start: u64,
    expected_len: u64,
    writer: &mut W,
) -> Result<VerifiedRowPack, FormatError> {
    reader.seek(SeekFrom::Start(start))?;
    let mut header_buf = [0u8; ROW_PACK_HEADER_LEN];
    reader.read_exact(&mut header_buf)?;
    let header = parse_row_pack_header(&header_buf)?;
    let expected_end = header
        .rows_offset
        .checked_add(header.rows_len)
        .ok_or_else(|| FormatError::new("row pack length overflow"))?;
    if expected_end != expected_len {
        return Err(FormatError::new("row pack length mismatch"));
    }
    let index_len = usize::try_from(header.index_len)
        .map_err(|_| FormatError::new("row pack index too large"))?;
    let mut index_bytes = vec![0u8; index_len];
    reader.read_exact(&mut index_bytes)?;
    if sha256(&index_bytes) != header.index_sha256 {
        return Err(FormatError::new("row pack index checksum mismatch"));
    }

    let mut file_hasher = Sha256::new();
    file_hasher.update(header_buf);
    writer.write_all(&header_buf)?;
    file_hasher.update(&index_bytes);
    writer.write_all(&index_bytes)?;

    let mut pre_iter = StreamIndexIter::new(
        &index_bytes,
        RECORD_INDEX_MAGIC,
        RECORD_INDEX_VERSION,
        &[1, 2, 3, 4, 5, 6],
        header.rows_len,
    )?;
    let mut ctx = RowRefContext::new();
    while let Some(entry) = pre_iter.next()? {
        let kind = RecordKind::from_u8(entry.kind)
            .ok_or_else(|| FormatError::new("row index kind out of range"))?;
        ctx.insert(kind, entry.key);
    }

    reader.seek(SeekFrom::Start(
        start
            .checked_add(header.rows_offset)
            .ok_or_else(|| FormatError::new("row pack offset overflow"))?,
    ))?;
    let mut iter = StreamIndexIter::new(
        &index_bytes,
        RECORD_INDEX_MAGIC,
        RECORD_INDEX_VERSION,
        &[1, 2, 3, 4, 5, 6],
        header.rows_len,
    )?;
    let mut row_buf = Vec::new();
    let mut root_hasher = Sha256::new();
    let mut bucket_hashers: Box<[[Sha256; 64]; 6]> = Box::new(std::array::from_fn(|_| {
        std::array::from_fn(|_| Sha256::new())
    }));
    let mut counts = RecordCounts::default();
    let mut previous: Option<(u8, u64)> = None;
    while let Some(entry) = iter.next()? {
        let kind = RecordKind::from_u8(entry.kind)
            .ok_or_else(|| FormatError::new("row index kind out of range"))?;
        let order = (entry.kind, entry.key);
        if let Some(prev) = previous {
            if order <= prev {
                return Err(FormatError::new("row order is not strictly sorted"));
            }
        }
        previous = Some(order);
        row_buf.resize(entry.len as usize, 0);
        reader.read_exact(&mut row_buf)?;
        writer.write_all(&row_buf)?;
        file_hasher.update(&row_buf);
        if row_content_hash(&row_buf) != entry.content_hash {
            return Err(FormatError::new("row content hash mismatch"));
        }
        let record = decode_row_with_context(&row_buf, &ctx)?;
        if record.kind != kind || record.key != entry.key {
            return Err(FormatError::new("row kind/key mismatch index"));
        }
        feed_root_hasher(&mut root_hasher, &record)?;
        match kind {
            RecordKind::Name => counts.name += 1,
            RecordKind::Node => counts.node += 1,
            RecordKind::Edge => counts.edge += 1,
            RecordKind::Geometry => counts.geometry += 1,
            RecordKind::ViaRestriction => counts.via_restriction += 1,
            RecordKind::Spatial => counts.spatial += 1,
        }
        let bucket = (record.key % 64) as usize;
        let hasher = &mut bucket_hashers[kind.index()][bucket];
        hasher.update(record.key.to_le_bytes());
        hasher.update(sha256(&record.payload));
    }
    let root_hash: [u8; 32] = root_hasher.finalize().into();
    if root_hash != header.root_hash {
        return Err(FormatError::new("row pack root hash mismatch"));
    }
    if counts != header.counts {
        return Err(FormatError::new("row pack decoded counts mismatch"));
    }
    let bucket_roots = bucket_hashers
        .iter_mut()
        .map(|kind_hashers| {
            kind_hashers
                .iter_mut()
                .map(|hasher| hex(&std::mem::replace(hasher, Sha256::new()).finalize()))
                .collect()
        })
        .collect();
    let file_sha256: [u8; 32] = file_hasher.finalize().into();
    Ok(VerifiedRowPack {
        header: header.clone(),
        summary: PackSummary {
            root_hash,
            file_sha256,
            counts,
        },
        bucket_roots,
    })
}

/// Stream-verify a row pack and return its summary without materializing rows.
pub fn verify_row_pack_summary(data: &[u8]) -> Result<PackSummary, FormatError> {
    let header = parse_row_pack_header(data)?;
    verify_full_layout(data, &header)?;
    let mut index_iter = RowPackRowIter::new(data)?;
    let mut ctx = RowRefContext::new();
    while let Some((entry, _)) = index_iter.next()? {
        ctx.insert(entry.kind, entry.key);
    }
    let mut rows = RowPackRowIter::new(data)?;
    let mut hasher = Sha256::new();
    let mut counts = RecordCounts::default();
    while let Some((entry, row)) = rows.next()? {
        if row_content_hash(row) != entry.content_hash {
            return Err(FormatError::new("row content hash mismatch"));
        }
        let record = decode_row_with_context(row, &ctx)?;
        if record.kind != entry.kind || record.key != entry.key {
            return Err(FormatError::new("row kind/key mismatch index"));
        }
        feed_root_hasher(&mut hasher, &record)?;
        match record.kind {
            RecordKind::Name => counts.name += 1,
            RecordKind::Node => counts.node += 1,
            RecordKind::Edge => counts.edge += 1,
            RecordKind::Geometry => counts.geometry += 1,
            RecordKind::ViaRestriction => counts.via_restriction += 1,
            RecordKind::Spatial => counts.spatial += 1,
        }
    }
    let root: [u8; 32] = hasher.finalize().into();
    if root != header.root_hash {
        return Err(FormatError::new("row pack root hash mismatch"));
    }
    if counts != header.counts {
        return Err(FormatError::new("row pack decoded counts mismatch"));
    }
    Ok(PackSummary {
        root_hash: root,
        file_sha256: sha256(data),
        counts,
    })
}

pub struct RowPackApplyResult {
    pub summary: PackSummary,
    pub file_len: u64,
    pub bucket_roots: Vec<Vec<String>>,
}

struct TargetRowWriter<'a, 'b> {
    ctx: &'a RowRefContext,
    rows: BufWriter<File>,
    idx: IndexFileWriter,
    rows_len: u64,
    root_hasher: Sha256,
    counts: RecordCounts,
    bucket_hashers: Box<[[Sha256; 64]; 6]>,
    _marker: std::marker::PhantomData<&'b ()>,
}

impl<'a, 'b> TargetRowWriter<'a, 'b> {
    fn emit(&mut self, record: &RawRecord) -> Result<(), FormatError> {
        let row = encode_row_with_context(record, self.ctx)?;
        if row.is_empty() || row.len() > MAX_RECORD_LEN {
            return Err(FormatError::new("row exceeds maximum record length"));
        }
        let len = u32::try_from(row.len()).map_err(|_| FormatError::new("row too long"))?;
        let offset = self.rows_len;
        let content_hash = row_content_hash(&row);
        self.idx
            .push(record.kind as u8, record.key, content_hash, offset, len)?;
        self.rows.write_all(&row)?;
        self.rows_len = self
            .rows_len
            .checked_add(u64::from(len))
            .ok_or_else(|| FormatError::new("row pack rows extent overflow"))?;
        feed_root_hasher(&mut self.root_hasher, record)?;
        match record.kind {
            RecordKind::Name => self.counts.name += 1,
            RecordKind::Node => self.counts.node += 1,
            RecordKind::Edge => self.counts.edge += 1,
            RecordKind::Geometry => self.counts.geometry += 1,
            RecordKind::ViaRestriction => self.counts.via_restriction += 1,
            RecordKind::Spatial => self.counts.spatial += 1,
        }
        let kind = record.kind.index();
        let bucket = (record.key % 64) as usize;
        let hasher = &mut self.bucket_hashers[kind][bucket];
        hasher.update(record.key.to_le_bytes());
        hasher.update(sha256(&record.payload));
        Ok(())
    }
}

fn temp_companion(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

struct BaseRowState {
    root_hasher: Sha256,
    counts: RecordCounts,
}

impl BaseRowState {
    fn new() -> Self {
        Self {
            root_hasher: Sha256::new(),
            counts: RecordCounts::default(),
        }
    }

    fn consume(
        &mut self,
        entry: &RowIndexEntry,
        row: &[u8],
        ctx: &RowRefContext,
    ) -> Result<RawRecord, FormatError> {
        if row_content_hash(row) != entry.content_hash {
            return Err(FormatError::new("row content hash mismatch"));
        }
        let record = decode_row_with_context(row, ctx)?;
        if record.kind != entry.kind || record.key != entry.key {
            return Err(FormatError::new("row kind/key mismatch index"));
        }
        feed_root_hasher(&mut self.root_hasher, &record)?;
        match record.kind {
            RecordKind::Name => self.counts.name += 1,
            RecordKind::Node => self.counts.node += 1,
            RecordKind::Edge => self.counts.edge += 1,
            RecordKind::Geometry => self.counts.geometry += 1,
            RecordKind::ViaRestriction => self.counts.via_restriction += 1,
            RecordKind::Spatial => self.counts.spatial += 1,
        }
        Ok(record)
    }
}

/// Stream-apply sorted router puts/deletes onto a base row pack, writing the
/// exact target row pack to `out_path`.
#[allow(clippy::too_many_arguments)]
pub fn apply_row_ops_to_row_pack_file(
    base_pack: &[u8],
    base_ctx: &RowRefContext,
    target_ctx: &RowRefContext,
    puts: &[RawRecord],
    deletes: &[(RecordKind, u64)],
    expected_base_root: Option<[u8; 32]>,
    out_path: &Path,
) -> Result<RowPackApplyResult, FormatError> {
    apply_row_ops_to_row_pack_file_with_progress(
        base_pack,
        base_ctx,
        target_ctx,
        puts,
        deletes,
        expected_base_root,
        out_path,
        &mut |_, _| {},
    )
}

/// Streaming apply with a `(processed_rows, total_rows)` progress callback.
#[allow(clippy::too_many_arguments)]
pub fn apply_row_ops_to_row_pack_file_with_progress(
    base_pack: &[u8],
    base_ctx: &RowRefContext,
    target_ctx: &RowRefContext,
    puts: &[RawRecord],
    deletes: &[(RecordKind, u64)],
    expected_base_root: Option<[u8; 32]>,
    out_path: &Path,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<RowPackApplyResult, FormatError> {
    for pair in puts.windows(2) {
        let a = (pair[0].kind as u8, pair[0].key);
        let b = (pair[1].kind as u8, pair[1].key);
        if a >= b {
            return Err(FormatError::new("patch put rows are not strictly sorted"));
        }
    }
    for pair in deletes.windows(2) {
        let a = (pair[0].0 as u8, pair[0].1);
        let b = (pair[1].0 as u8, pair[1].1);
        if a >= b {
            return Err(FormatError::new(
                "patch delete keys are not strictly sorted",
            ));
        }
    }
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let rows_tmp = temp_companion(out_path, ".rows.tmp");
    let idx_tmp = temp_companion(out_path, ".idx.tmp");
    let result = (|| -> Result<RowPackApplyResult, FormatError> {
        let mut base_iter = RowPackRowIter::new(base_pack)?;
        let base_header = base_iter.header.clone();
        let rows_file = File::create(&rows_tmp)?;
        let idx_file = File::create(&idx_tmp)?;
        let rows_writer = BufWriter::with_capacity(256 * 1024, rows_file);
        let idx_writer = BufWriter::with_capacity(256 * 1024, idx_file);
        let mut writer = TargetRowWriter {
            ctx: target_ctx,
            rows: rows_writer,
            idx: IndexFileWriter::new(idx_writer, RECORD_INDEX_MAGIC, RECORD_INDEX_VERSION, 6)?,
            rows_len: 0,
            root_hasher: Sha256::new(),
            counts: RecordCounts::default(),
            bucket_hashers: Box::new(std::array::from_fn(|_| {
                std::array::from_fn(|_| Sha256::new())
            })),
            _marker: std::marker::PhantomData,
        };
        let mut base_state = BaseRowState::new();
        let mut base_pending = base_iter.next()?;
        let base_total = base_header.record_count;
        let mut last_reported = 0u64;
        progress(0, base_total);
        let mut put_idx = 0usize;
        let mut del_idx = 0usize;
        let put_key = |i: usize| puts.get(i).map(|r| (r.kind as u8, r.key));
        let del_key = |i: usize| deletes.get(i).map(|(k, key)| (*k as u8, *key));
        loop {
            if let (Some(pk), Some(dk)) = (put_key(put_idx), del_key(del_idx)) {
                if pk == dk {
                    return Err(FormatError::new("patch key is both put and deleted"));
                }
            }
            let base_key = base_pending.as_ref().map(|(e, _)| (e.kind as u8, e.key));
            match base_key {
                Some(bk) => {
                    let dk = del_key(del_idx);
                    let pk = put_key(put_idx);
                    if let Some(dk) = dk {
                        if dk < bk {
                            return Err(FormatError::new(format!(
                                "patch deletes missing record kind={} key={}",
                                dk.0, dk.1
                            )));
                        }
                    }
                    if pk.is_some_and(|pk| pk < bk) {
                        let record = &puts[put_idx];
                        writer.emit(record)?;
                        put_idx += 1;
                    } else {
                        let (entry, row) = base_pending.take().unwrap();
                        let base_record = base_state.consume(&entry, row, base_ctx)?;
                        base_pending = base_iter.next()?;
                        let deleted = dk == Some(bk);
                        let replaced = pk == Some(bk);
                        if deleted {
                            if replaced {
                                return Err(FormatError::new("patch key is both put and deleted"));
                            }
                            del_idx += 1;
                        } else if replaced {
                            writer.emit(&puts[put_idx])?;
                            put_idx += 1;
                        } else {
                            writer.emit(&base_record)?;
                        }
                    }
                }
                None => {
                    if del_idx < deletes.len() {
                        let (kind, key) = deletes[del_idx];
                        return Err(FormatError::new(format!(
                            "patch deletes missing record kind={} key={}",
                            kind as u8, key
                        )));
                    }
                    if put_idx < puts.len() {
                        writer.emit(&puts[put_idx])?;
                        put_idx += 1;
                    } else {
                        break;
                    }
                }
            }
            let seen = base_header.record_count.min(base_iter.seen);
            if seen.saturating_sub(last_reported) >= 4096 || seen >= base_header.record_count {
                last_reported = seen;
                progress(seen, base_header.record_count);
            }
        }
        progress(base_total, base_total);
        let base_root: [u8; 32] = base_state.root_hasher.finalize().into();
        if base_root != base_header.root_hash {
            return Err(FormatError::new("row pack root hash mismatch"));
        }
        if base_state.counts != base_header.counts {
            return Err(FormatError::new("row pack decoded counts mismatch"));
        }
        if let Some(expected) = expected_base_root {
            if base_root != expected {
                return Err(FormatError::new("patch source record root mismatch"));
            }
        }
        let root_hash: [u8; 32] = writer.root_hasher.finalize().into();
        let counts = writer.counts;
        let rows_len = writer.rows_len;
        let bucket_roots: Vec<Vec<String>> = writer
            .bucket_hashers
            .iter_mut()
            .map(|kind_hashers| {
                kind_hashers
                    .iter_mut()
                    .map(|hasher| {
                        let digest = std::mem::replace(hasher, Sha256::new()).finalize();
                        hex(&digest)
                    })
                    .collect()
            })
            .collect();
        let TargetRowWriter { mut rows, idx, .. } = writer;
        rows.flush()?;
        drop(rows);
        idx.finish()?;
        let index_len = std::fs::metadata(&idx_tmp)?.len();
        let index_sha256 = sha256_file(&idx_tmp)?;
        let rows_offset = (ROW_PACK_HEADER_LEN as u64)
            .checked_add(index_len)
            .ok_or_else(|| FormatError::new("row pack index extent overflow"))?;
        let header = RowPackHeader {
            record_count: counts.name
                + counts.node
                + counts.edge
                + counts.geometry
                + counts.via_restriction
                + counts.spatial,
            index_offset: ROW_PACK_HEADER_LEN as u64,
            index_len,
            rows_offset,
            rows_len,
            root_hash,
            index_sha256,
            counts: counts.clone(),
        };
        let header_bytes = header.encode();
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
        let file_len = (ROW_PACK_HEADER_LEN as u64)
            .checked_add(index_len)
            .and_then(|v| v.checked_add(rows_len))
            .ok_or_else(|| FormatError::new("row pack length overflow"))?;
        let file_sha256: [u8; 32] = file_hasher.finalize().into();
        Ok(RowPackApplyResult {
            summary: PackSummary {
                root_hash,
                file_sha256,
                counts,
            },
            file_len,
            bucket_roots,
        })
    })();
    let _ = std::fs::remove_file(&rows_tmp);
    let _ = std::fs::remove_file(&idx_tmp);
    result
}

/// Fast row-pack apply: unchanged base rows are copied as raw wire bytes and
/// only changed/inserted rows are encoded. The target row-pack root/counts come
/// from the patch; the caller verifies `summary.file_sha256` against the patch
/// digest, which proves the entire target pack byte-for-byte. Bucket roots are
/// zero placeholders, matching fast install (the router/update path ignores them).
#[allow(clippy::too_many_arguments)]
pub fn apply_row_ops_to_row_pack_file_fast(
    base_pack: &[u8],
    target_ctx: &RowRefContext,
    puts: &[RawRecord],
    deletes: &[(RecordKind, u64)],
    target_root: [u8; 32],
    target_counts: &RecordCounts,
    out_path: &Path,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<RowPackApplyResult, FormatError> {
    for pair in puts.windows(2) {
        let a = (pair[0].kind as u8, pair[0].key);
        let b = (pair[1].kind as u8, pair[1].key);
        if a >= b {
            return Err(FormatError::new("patch put rows are not strictly sorted"));
        }
    }
    for pair in deletes.windows(2) {
        let a = (pair[0].0 as u8, pair[0].1);
        let b = (pair[1].0 as u8, pair[1].1);
        if a >= b {
            return Err(FormatError::new(
                "patch delete keys are not strictly sorted",
            ));
        }
    }
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let rows_tmp = temp_companion(out_path, ".rows.tmp");
    let idx_tmp = temp_companion(out_path, ".idx.tmp");
    let result = (|| -> Result<RowPackApplyResult, FormatError> {
        let mut base_iter = RowPackRowIter::new(base_pack)?;
        let base_header = base_iter.header.clone();
        let rows_file = File::create(&rows_tmp)?;
        let idx_file = File::create(&idx_tmp)?;
        let mut rows = BufWriter::with_capacity(256 * 1024, rows_file);
        let mut idx = IndexFileWriter::new(
            BufWriter::with_capacity(256 * 1024, idx_file),
            RECORD_INDEX_MAGIC,
            RECORD_INDEX_VERSION,
            6,
        )?;
        let mut rows_len = 0u64;
        let mut counts = RecordCounts::default();
        let mut base_pending = base_iter.next()?;
        let base_total = base_header.record_count;
        let mut last_reported = 0u64;
        progress(0, base_total);
        let mut put_idx = 0usize;
        let mut del_idx = 0usize;
        let put_key = |i: usize| puts.get(i).map(|r| (r.kind as u8, r.key));
        let del_key = |i: usize| deletes.get(i).map(|(k, key)| (*k as u8, *key));
        loop {
            if let (Some(pk), Some(dk)) = (put_key(put_idx), del_key(del_idx)) {
                if pk == dk {
                    return Err(FormatError::new("patch key is both put and deleted"));
                }
            }
            let base_key = base_pending.as_ref().map(|(e, _)| (e.kind as u8, e.key));
            match base_key {
                Some(bk) => {
                    let dk = del_key(del_idx);
                    let pk = put_key(put_idx);
                    if let Some(dk) = dk {
                        if dk < bk {
                            return Err(FormatError::new(format!(
                                "patch deletes missing record kind={} key={}",
                                dk.0, dk.1
                            )));
                        }
                    }
                    if pk.is_some_and(|pk| pk < bk) {
                        let record = &puts[put_idx];
                        let bytes = encode_row_with_context(record, target_ctx)?;
                        let hash = row_content_hash(&bytes);
                        emit_raw_row(
                            &mut rows,
                            &mut idx,
                            &mut rows_len,
                            &mut counts,
                            record.kind,
                            record.key,
                            hash,
                            &bytes,
                        )?;
                        put_idx += 1;
                    } else {
                        let (entry, raw) = base_pending.take().unwrap();
                        base_pending = base_iter.next()?;
                        let deleted = dk == Some(bk);
                        let replaced = pk == Some(bk);
                        if deleted {
                            if replaced {
                                return Err(FormatError::new("patch key is both put and deleted"));
                            }
                            del_idx += 1;
                        } else if replaced {
                            let record = &puts[put_idx];
                            let bytes = encode_row_with_context(record, target_ctx)?;
                            let hash = row_content_hash(&bytes);
                            emit_raw_row(
                                &mut rows,
                                &mut idx,
                                &mut rows_len,
                                &mut counts,
                                record.kind,
                                record.key,
                                hash,
                                &bytes,
                            )?;
                            put_idx += 1;
                        } else {
                            emit_raw_row(
                                &mut rows,
                                &mut idx,
                                &mut rows_len,
                                &mut counts,
                                entry.kind,
                                entry.key,
                                entry.content_hash,
                                raw,
                            )?;
                        }
                    }
                }
                None => {
                    if del_idx < deletes.len() {
                        let (kind, key) = deletes[del_idx];
                        return Err(FormatError::new(format!(
                            "patch deletes missing record kind={} key={}",
                            kind as u8, key
                        )));
                    }
                    if put_idx < puts.len() {
                        let record = &puts[put_idx];
                        let bytes = encode_row_with_context(record, target_ctx)?;
                        let hash = row_content_hash(&bytes);
                        emit_raw_row(
                            &mut rows,
                            &mut idx,
                            &mut rows_len,
                            &mut counts,
                            record.kind,
                            record.key,
                            hash,
                            &bytes,
                        )?;
                        put_idx += 1;
                    } else {
                        break;
                    }
                }
            }
            let seen = base_total.min(base_iter.seen);
            if seen.saturating_sub(last_reported) >= 4096 || seen >= base_total {
                last_reported = seen;
                progress(seen, base_total);
            }
        }
        progress(base_total, base_total);
        rows.flush()?;
        drop(rows);
        idx.finish()?;
        if counts != *target_counts {
            return Err(FormatError::new("patch target row pack counts mismatch"));
        }
        let index_len = std::fs::metadata(&idx_tmp)?.len();
        let index_sha256 = sha256_file(&idx_tmp)?;
        let rows_offset = (ROW_PACK_HEADER_LEN as u64)
            .checked_add(index_len)
            .ok_or_else(|| FormatError::new("row pack index extent overflow"))?;
        let header = RowPackHeader {
            record_count: counts.name
                + counts.node
                + counts.edge
                + counts.geometry
                + counts.via_restriction
                + counts.spatial,
            index_offset: ROW_PACK_HEADER_LEN as u64,
            index_len,
            rows_offset,
            rows_len,
            root_hash: target_root,
            index_sha256,
            counts: counts.clone(),
        };
        let header_bytes = header.encode();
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
        let file_sha256: [u8; 32] = file_hasher.finalize().into();
        let file_len = (ROW_PACK_HEADER_LEN as u64)
            .checked_add(index_len)
            .and_then(|v| v.checked_add(rows_len))
            .ok_or_else(|| FormatError::new("row pack length overflow"))?;
        Ok(RowPackApplyResult {
            summary: PackSummary {
                root_hash: target_root,
                file_sha256,
                counts,
            },
            file_len,
            bucket_roots: vec![vec!["0".repeat(64); 64]; 6],
        })
    })();
    let _ = std::fs::remove_file(&rows_tmp);
    let _ = std::fs::remove_file(&idx_tmp);
    result
}

#[allow(clippy::too_many_arguments)]
fn emit_raw_row(
    rows: &mut BufWriter<File>,
    idx: &mut IndexFileWriter,
    rows_len: &mut u64,
    counts: &mut RecordCounts,
    kind: RecordKind,
    key: u64,
    content_hash: u64,
    bytes: &[u8],
) -> Result<(), FormatError> {
    if bytes.is_empty() || bytes.len() > MAX_RECORD_LEN {
        return Err(FormatError::new("row exceeds maximum record length"));
    }
    let len = u32::try_from(bytes.len()).map_err(|_| FormatError::new("row too long"))?;
    let offset = *rows_len;
    idx.push(kind as u8, key, content_hash, offset, len)?;
    rows.write_all(bytes)?;
    *rows_len = rows_len
        .checked_add(u64::from(len))
        .ok_or_else(|| FormatError::new("row pack rows extent overflow"))?;
    match kind {
        RecordKind::Name => counts.name += 1,
        RecordKind::Node => counts.node += 1,
        RecordKind::Edge => counts.edge += 1,
        RecordKind::Geometry => counts.geometry += 1,
        RecordKind::ViaRestriction => counts.via_restriction += 1,
        RecordKind::Spatial => counts.spatial += 1,
    }
    Ok(())
}

fn hex(digest: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(digest.len() * 2);
    for &byte in digest {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}
