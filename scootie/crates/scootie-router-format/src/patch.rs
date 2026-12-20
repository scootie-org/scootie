//! Self-describing phone-to-scooter patch container (`SCRPATCH` v2/v3/v4/v5).
//!
//! All integers are little-endian. Magic: `"SCRPATCH"` (8 bytes):
//! `version u32 | flags u32`.
//!
//! Flags: bit0 compact router rows, bit1 v4 raw-DEFLATE body, bit2 v4
//! structured tile-put codec wire, bit3 v4 geocoder row mode byte / XOR.
//!
//! Fixed header (through `metadata_len`): 442 bytes (v2) or 578 bytes
//! (v3/v4/v5): source/source-records/target/tile/router/geocoder/metadata/
//! router-records/router-pack/geocoder-bin roots and hashes (10 * 32 bytes),
//! router counts (6 * u64), tiles/router-chunks/geocoder-chunks counts and
//! geocoder-bin length (4 * u64), router chunk metadata (id u64, section u8,
//! ordinal u32, codec u8), region_len u16, version_len u16, metadata_len u64.
//! v3/v4/v5 append geocoder-pack root/hash/index-hash/len/counts (3 * 32 + 5 * 8
//! bytes, total 578). v4/v5 append body_raw_len u64 and body_comp_len u64
//! (total 594).
//!
//! v2/v3 store region, version, and metadata uncompressed, then the body
//! (`count|ops`). v2 has 6 count varints and no geocoder row ops. v3 has 8
//! count varints plus geocoder row ops. v4 stores region and version
//! uncompressed after the header; its body is v3 bytes after region/version
//! (metadata + 8 count varints + ops). When flag bit1 is set the body is one
//! raw DEFLATE stream (RFC 1951, zlib `deflateInit2(..., -15, 8, ...)` level 9,
//! no zlib/gzip wrapper or checksum) of `body_raw_len` bytes stored in
//! `body_comp_len` bytes. When bit1 is clear `body_raw_len == body_comp_len`
//! and the body is stored verbatim. The body must end exactly at the stream
//! end with no trailing bytes.
//!
//! Body layout: metadata bytes | put_count varint | delete_count varint |
//! tile_put_count varint | tile_delete_count varint | geocoder_put_count
//! varint | geocoder_delete_count varint | [v3/v4] geocoder_row_put_count
//! varint | geocoder_row_delete_count varint | router puts | router deletes |
//! tile puts | tile deletes | geocoder chunk puts/deletes | [v3/v4] geocoder
//! row puts/deletes.
//!
//! v2/v3/v4 router puts: row_len varint, compact SCRROW1 row bytes (sorted
//! kind,key). v5 router puts: tag u8 (low 3 bits kind 1..=6, bit3 mode,
//! bits 4..=7 zero). Mode 0 raw stores `row_len varint, compact row bytes`.
//! Mode 1 XOR stores `key u64, new_len varint, delta_len varint, delta bytes`
//! where `new_len = delta_len = new compact row length` and
//! `delta[i] = new[i] ^ old.get(i).unwrap_or(0)` against the old compact row
//! bytes for `(kind,key)` in the base row pack. XOR rows require the base row
//! pack; reconstructed rows are decoded with the target context and verified
//! by the target row pack root, counts, pack SHA-256, and component root.
//! Router deletes: per kind 1..=6, count varint, first key u64, deltas varints.
//! Tile deletes: z u8, x u32, y u32. Geocoder chunk puts: id u64, section u8,
//! ordinal u32, raw_len u32, codec u8, sha256[32], len varint, bytes.
//! Geocoder chunk deletes: section u8, ordinal u32. Geocoder row deletes: per
//! kind 1..=4, count varint, first key u64, key deltas varints.
//!
//! v2/v3 tile puts: z u8, x u32, y u32, len varint, sha256[32], raw bytes.
//! v4 tile puts when bit2 is set: z u8, x u32, y u32, codec u8
//! (0 raw, 1 raw-DEFLATE, 2 raw-DEFLATE with old tile as preset dictionary),
//! raw_len u32, target raw sha256[32], stored_len u32, stored bytes.
//! Codec 1/2 raw DEFLATE uses wbits -15 level 9; codec 2 must be inflated with
//! `inflateSetDictionary(old_tile)` (zlib's last 32 KiB window is used).
//!
//! v2/v3 geocoder row puts: kind u8 (1 place, 2 alias, 3 street, 4 house),
//! key u64, payload_len varint, payload bytes (sorted kind,key).
//! v4 when bit3 is set: kind u8, key u64, mode u8, then mode 0 raw
//! (`payload_len varint, payload`) or mode 1 XOR (`new_len varint, delta_len
//! varint, delta bytes`) where `new_len = new.len()`, `delta_len = new_len`,
//! and `delta[i] = new[i] ^ old.get(i).unwrap_or(0)` against the old row
//! payload for the same `(kind,key)`; missing old bytes are zero. XOR rows
//! require the old row; reconstructed rows are rebuilt into the target
//! `SCRGEO1` pack and verified by its index/content hashes and pack roots.
//!
//! Legacy encoders `encode_patch` / `encode_patch_with_context` emit v3. V4
//! uses `encode_patch_v4` / `encode_patch_v4_with_context` /
//! `encode_patch_v4_with_options`. V5 uses `encode_patch_v5` /
//! `encode_patch_v5_with_context` / `encode_patch_v5_with_options` and adds
//! router row XOR deltas. `decode_patch*` auto-detects v2/v3/v4/v5.
//! `encode_tile_put`, `decode_tile_patch`, `decode_patch_tile_puts`,
//! `apply_patch_to_tile_digests_with_tiles`, and
//! `apply_patch_to_geocoder_pack` mirror the C++ client path.

use std::collections::BTreeMap;
use std::io::Write;

use sha2::{Digest, Sha256};

use crate::codec::RawRecord;
use crate::flate::{raw_deflate, raw_inflate};
use crate::geocoder_pack::{
    apply_geocoder_row_ops_to_pack_file, apply_geocoder_row_ops_to_pack_file_fast,
    decode_geocoder_row_pack, diff_geocoder_packs, encode_geocoder_row_pack, geocoder_pack_summary,
    GeocoderPackConfig, GeocoderPackSummary, GeocoderRecord, GeocoderRecordCounts,
    GeocoderRecordKind,
};
use crate::model::*;
use crate::pack::{root_hash, sort_records, RecordCounts};
use crate::row::{
    apply_row_ops_to_row_pack_file_fast, apply_row_ops_to_row_pack_file_with_progress,
    decode_row_key, decode_row_pack, decode_row_with_context, encode_row, encode_row_pack,
    encode_row_with_context, parse_row_pack_header, row_content_hash, row_kind, row_pack_index,
    row_pack_row_bytes, row_pack_summary, row_uses_full_refs, RowPackApplyResult, RowPackRowIter,
    RowRefContext,
};
use crate::scootiemap::{
    compute_chunk_component_root, compute_chunk_component_root_single,
    compute_image_root_from_parts, compute_tile_component_root, decode_geocoder_chunks,
    ComponentChunk, ComponentKind, CODEC_RAW, CODEC_ZSTD, GEOCODER_SECTION_HEADER,
};
use crate::tiles::TileKey;
use crate::FormatError;

pub const PATCH_MAGIC: &[u8; 8] = b"SCRPATCH";
/// Legacy encoder version (v3 wire); v2 is decode-only.
pub const PATCH_VERSION: u32 = 3;
pub const PATCH_VERSION_V4: u32 = 4;
pub const PATCH_VERSION_V5: u32 = 5;
pub const PATCH_FLAG_COMPACT_ROWS: u32 = 1;
/// v4: patch body (metadata + count varints + ops) is raw DEFLATE (RFC 1951).
pub const PATCH_FLAG_BODY_DEFLATE: u32 = 1 << 1;
/// v4: tile puts use the structured codec/raw_len/sha256/stored_len wire.
pub const PATCH_FLAG_TILE_CODEC: u32 = 1 << 2;
/// v4: geocoder row puts carry a per-row mode byte (0 raw, 1 XOR delta).
pub const PATCH_FLAG_GEOCODER_XOR: u32 = 1 << 3;

pub const TILE_PUT_CODEC_RAW: u8 = 0;
pub const TILE_PUT_CODEC_DEFLATE: u8 = 1;
pub const TILE_PUT_CODEC_DEFLATE_DICT: u8 = 2;
pub const TILE_DEFLATE_LEVEL: u32 = 9;

pub const GEOCODER_ROW_MODE_RAW: u8 = 0;
pub const GEOCODER_ROW_MODE_XOR: u8 = 1;
pub const ROUTER_ROW_MODE_RAW: u8 = 0;
pub const ROUTER_ROW_MODE_XOR: u8 = 1;

const MAX_PATCH_OPS: usize = 100_000_000;
const MAX_RECORD_LEN: usize = 64 * 1024 * 1024;
const MAX_TILE_PAYLOAD_LEN: usize = 512 * 1024 * 1024;
const MAX_CHUNK_BYTES: usize = 2 * 1024 * 1024 * 1024;
const MAX_CHUNK_RAW_LEN: u32 = 2 * 1024 * 1024 * 1024;
const MAX_METADATA_LEN: usize = 64 * 1024 * 1024;
const MAX_GEOCODER_BIN_LEN: u64 = 2 * 1024 * 1024 * 1024;
const MAX_GEOCODER_PACK_LEN: u64 = 4 * 1024 * 1024 * 1024;
const V2_FIXED_HEADER_LEN: usize = 16 + 10 * 32 + 6 * 8 + 4 * 8 + 8 + 1 + 4 + 1 + 2 + 2 + 8;
const _: () = assert!(V2_FIXED_HEADER_LEN == 442);
const FIXED_HEADER_LEN: usize =
    16 + 10 * 32 + 6 * 8 + 4 * 8 + 8 + 1 + 4 + 1 + 2 + 2 + 8 + 3 * 32 + 5 * 8;
const _: () = assert!(FIXED_HEADER_LEN == 578);
const V4_FIXED_HEADER_LEN: usize = FIXED_HEADER_LEN + 16;
const _: () = assert!(V4_FIXED_HEADER_LEN == 594);
const MAX_PATCH_BODY_LEN: usize = 1024 * 1024 * 1024;

/// Structured v4 tile PUT wire record. `stored` is the target raw tile bytes
/// for codec 0, or raw DEFLATE bytes for codecs 1/2.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TilePatch {
    pub key: TileKey,
    pub codec: u8,
    pub raw_len: u32,
    pub sha256: [u8; 32],
    pub stored: Vec<u8>,
}

impl TilePatch {
    pub fn decode(&self, old_tile: Option<&[u8]>) -> Result<Vec<u8>, FormatError> {
        decode_tile_patch(
            &self.stored,
            self.codec,
            self.raw_len,
            self.sha256,
            old_tile,
        )
    }
}

/// Structured v4 geocoder row PUT. Mode 0 stores the target payload bytes;
/// mode 1 has `new_len = new.len()` and `delta_len = new_len` with
/// `delta[i] = new[i] ^ old.get(i).unwrap_or(0)` for `0..new_len`; missing old
/// bytes beyond the old row length are zero.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeocoderRowPatch {
    pub kind: GeocoderRecordKind,
    pub key: u64,
    pub mode: u8,
    pub new_len: u32,
    pub data: Vec<u8>,
}

/// Structured v5 router row PUT. Mode 0 `data` is the compact row bytes;
/// mode 1 `data` is the XOR delta against the old compact row bytes with
/// `delta[i] = new[i] ^ old.get(i).unwrap_or(0)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouterRowPatch {
    pub kind: RecordKind,
    pub key: u64,
    pub mode: u8,
    pub new_len: u32,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Patch {
    pub region: String,
    pub version: String,
    /// Source image root (`ImageSummary::root`); `None` means any base slot.
    pub source_root: Option<[u8; 32]>,
    /// Source router record-set root; `None` skips record-level source check.
    pub source_records_root: Option<[u8; 32]>,
    /// Target image root (`ImageSummary::root`).
    pub target_root: [u8; 32],
    pub tile_root: [u8; 32],
    pub router_root: [u8; 32],
    pub geocoder_root: [u8; 32],
    pub metadata_sha256: [u8; 32],
    /// Target row pack canonical record root (`RowPackHeader::root_hash`).
    pub router_records_root: [u8; 32],
    /// Target row pack file SHA-256.
    pub router_pack_sha256: [u8; 32],
    pub geocoder_bin_len: u64,
    pub geocoder_bin_sha256: [u8; 32],
    /// Target `SCRGEO1` geocoder record pack metadata (all zero if unused).
    pub geocoder_pack_root: [u8; 32],
    pub geocoder_pack_sha256: [u8; 32],
    pub geocoder_pack_index_sha256: [u8; 32],
    pub geocoder_pack_len: u64,
    pub geocoder_pack_counts: GeocoderRecordCounts,
    /// Target router record counts (for `apply_patch` verification).
    pub target_counts: RecordCounts,
    pub tiles_count: u64,
    pub router_chunks_count: u64,
    pub geocoder_chunks_count: u64,
    /// Metadata of the single raw-codec router row-pack chunk.
    pub router_chunk_id: u64,
    pub router_chunk_section: u8,
    pub router_chunk_ordinal: u32,
    pub router_chunk_codec: u8,
    pub metadata: Vec<u8>,
    pub puts: Vec<RawRecord>,
    pub deletes: Vec<(RecordKind, u64)>,
    pub tile_puts: Vec<(TileKey, Vec<u8>)>,
    /// Structured v4 tile puts (decoded v4 wire or pre-encoded puts).
    pub tile_patches: Vec<TilePatch>,
    pub tile_deletes: Vec<TileKey>,
    pub geocoder_put_chunks: Vec<ComponentChunk>,
    pub geocoder_delete_chunks: Vec<(u8, u32)>,
    pub geocoder_puts: Vec<GeocoderRecord>,
    /// Structured v4 geocoder row puts with per-row raw/XOR mode.
    pub geocoder_row_patches: Vec<GeocoderRowPatch>,
    pub geocoder_deletes: Vec<(GeocoderRecordKind, u64)>,
}

fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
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
            .ok_or_else(|| FormatError::new("patch length overflow"))?;
        if end > self.data.len() {
            return Err(FormatError::new("truncated patch"));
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
                return Err(FormatError::new("patch varint overflow"));
            }
            if i > 0 && byte == 0 {
                return Err(FormatError::new("patch non-minimal varint"));
            }
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
            shift += 7;
        }
        Err(FormatError::new("patch varint too long"))
    }

    fn finish(&self) -> Result<(), FormatError> {
        if self.pos == self.data.len() {
            Ok(())
        } else {
            Err(FormatError::new("trailing bytes in patch"))
        }
    }
}

fn counts_array(counts: &RecordCounts) -> [u64; 6] {
    [
        counts.name,
        counts.node,
        counts.edge,
        counts.geometry,
        counts.via_restriction,
        counts.spatial,
    ]
}

fn counts_from_array(values: [u64; 6]) -> RecordCounts {
    RecordCounts {
        name: values[0],
        node: values[1],
        edge: values[2],
        geometry: values[3],
        via_restriction: values[4],
        spatial: values[5],
    }
}

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

fn validate_router_keys(
    puts: &[RawRecord],
    deletes: &[(RecordKind, u64)],
) -> Result<(), FormatError> {
    let mut put_keys: Vec<(u8, u64)> = puts.iter().map(|r| (r.kind as u8, r.key)).collect();
    put_keys.sort_unstable();
    if put_keys.windows(2).any(|w| w[0] == w[1]) {
        return Err(FormatError::new("duplicate patch put key"));
    }
    let mut delete_keys: Vec<(u8, u64)> = deletes.iter().map(|(k, key)| (*k as u8, *key)).collect();
    delete_keys.sort_unstable();
    if delete_keys.windows(2).any(|w| w[0] == w[1]) {
        return Err(FormatError::new("duplicate patch delete key"));
    }
    let mut i = 0usize;
    let mut j = 0usize;
    while i < put_keys.len() && j < delete_keys.len() {
        match put_keys[i].cmp(&delete_keys[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                return Err(FormatError::new("patch key is both put and deleted"))
            }
        }
    }
    Ok(())
}

fn validate_tile_ops(
    tile_puts: &[(TileKey, Vec<u8>)],
    tile_deletes: &[TileKey],
) -> Result<(), FormatError> {
    let mut put_keys: Vec<TileKey> = tile_puts.iter().map(|(k, _)| *k).collect();
    if put_keys.len() > MAX_PATCH_OPS {
        return Err(FormatError::new("too many tile puts in patch"));
    }
    for (_, bytes) in tile_puts {
        if bytes.len() > MAX_TILE_PAYLOAD_LEN {
            return Err(FormatError::new("patch tile payload too large"));
        }
    }
    put_keys.sort_unstable();
    if put_keys.windows(2).any(|w| w[0] == w[1]) {
        return Err(FormatError::new("duplicate patch tile put key"));
    }
    let mut delete_keys = tile_deletes.to_vec();
    if delete_keys.len() > MAX_PATCH_OPS {
        return Err(FormatError::new("too many tile deletes in patch"));
    }
    delete_keys.sort_unstable();
    if delete_keys.windows(2).any(|w| w[0] == w[1]) {
        return Err(FormatError::new("duplicate patch tile delete key"));
    }
    let mut i = 0usize;
    let mut j = 0usize;
    while i < put_keys.len() && j < delete_keys.len() {
        match put_keys[i].cmp(&delete_keys[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                return Err(FormatError::new("patch tile key is both put and deleted"))
            }
        }
    }
    Ok(())
}

fn validate_tile_patches(
    tile_patches: &[TilePatch],
    tile_deletes: &[TileKey],
) -> Result<(), FormatError> {
    if tile_patches.len() > MAX_PATCH_OPS {
        return Err(FormatError::new("too many tile puts in patch"));
    }
    let mut put_keys: Vec<TileKey> = tile_patches.iter().map(|p| p.key).collect();
    put_keys.sort_unstable();
    if put_keys.windows(2).any(|w| w[0] == w[1]) {
        return Err(FormatError::new("duplicate patch tile put key"));
    }
    for patch in tile_patches {
        if patch.raw_len as usize > MAX_TILE_PAYLOAD_LEN
            || patch.stored.len() > MAX_TILE_PAYLOAD_LEN
        {
            return Err(FormatError::new("patch tile payload too large"));
        }
        match patch.codec {
            TILE_PUT_CODEC_RAW => {
                if patch.stored.len() != patch.raw_len as usize {
                    return Err(FormatError::new("raw tile patch length mismatch"));
                }
                if sha256(&patch.stored) != patch.sha256 {
                    return Err(FormatError::new("raw tile patch sha256 mismatch"));
                }
            }
            TILE_PUT_CODEC_DEFLATE | TILE_PUT_CODEC_DEFLATE_DICT => {}
            _ => return Err(FormatError::new("patch tile codec unsupported")),
        }
    }
    let mut delete_keys = tile_deletes.to_vec();
    if delete_keys.len() > MAX_PATCH_OPS {
        return Err(FormatError::new("too many tile deletes in patch"));
    }
    delete_keys.sort_unstable();
    if delete_keys.windows(2).any(|w| w[0] == w[1]) {
        return Err(FormatError::new("duplicate patch tile delete key"));
    }
    let mut i = 0usize;
    let mut j = 0usize;
    while i < put_keys.len() && j < delete_keys.len() {
        match put_keys[i].cmp(&delete_keys[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                return Err(FormatError::new("patch tile key is both put and deleted"))
            }
        }
    }
    Ok(())
}

fn validate_geocoder_row_patches(
    puts: &[GeocoderRowPatch],
    deletes: &[(GeocoderRecordKind, u64)],
) -> Result<(), FormatError> {
    if puts.len() > MAX_PATCH_OPS || deletes.len() > MAX_PATCH_OPS {
        return Err(FormatError::new("too many geocoder row patch operations"));
    }
    let mut put_keys: Vec<(u8, u64)> = puts.iter().map(|r| (r.kind.as_u8(), r.key)).collect();
    put_keys.sort_unstable();
    if put_keys.windows(2).any(|w| w[0] == w[1]) {
        return Err(FormatError::new("duplicate geocoder row put key"));
    }
    for row in puts {
        if row.new_len == 0 || row.new_len as usize > MAX_RECORD_LEN {
            return Err(FormatError::new("geocoder row payload length out of range"));
        }
        match row.mode {
            GEOCODER_ROW_MODE_RAW => {
                if row.data.len() != row.new_len as usize || row.data.is_empty() {
                    return Err(FormatError::new("geocoder raw row length mismatch"));
                }
            }
            GEOCODER_ROW_MODE_XOR => {
                if row.data.len() != row.new_len as usize || row.data.len() > MAX_RECORD_LEN {
                    return Err(FormatError::new("geocoder XOR row length out of range"));
                }
            }
            _ => return Err(FormatError::new("geocoder row mode unsupported")),
        }
    }
    let mut delete_keys: Vec<(u8, u64)> = deletes
        .iter()
        .map(|(kind, key)| (kind.as_u8(), *key))
        .collect();
    delete_keys.sort_unstable();
    if delete_keys.windows(2).any(|w| w[0] == w[1]) {
        return Err(FormatError::new("duplicate geocoder row delete key"));
    }
    let mut i = 0usize;
    let mut j = 0usize;
    while i < put_keys.len() && j < delete_keys.len() {
        match put_keys[i].cmp(&delete_keys[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                return Err(FormatError::new("geocoder row key is both put and deleted"))
            }
        }
    }
    Ok(())
}

fn validate_geocoder_ops(
    chunks: &[ComponentChunk],
    deletes: &[(u8, u32)],
) -> Result<(), FormatError> {
    if chunks.len() > MAX_PATCH_OPS || deletes.len() > MAX_PATCH_OPS {
        return Err(FormatError::new("too many geocoder patch operations"));
    }
    let mut keys: Vec<(u8, u32)> = chunks.iter().map(|c| (c.section, c.ordinal)).collect();
    keys.sort_unstable();
    if keys.windows(2).any(|w| w[0] == w[1]) {
        return Err(FormatError::new("duplicate geocoder patch chunk key"));
    }
    let mut ids: Vec<u64> = chunks.iter().map(|c| c.id).collect();
    ids.sort_unstable();
    if ids.windows(2).any(|w| w[0] == w[1]) {
        return Err(FormatError::new("duplicate geocoder patch chunk id"));
    }
    for chunk in chunks {
        if chunk.section > GEOCODER_SECTION_HEADER {
            return Err(FormatError::new(
                "geocoder patch chunk section out of range",
            ));
        }
        if chunk.codec != CODEC_RAW && chunk.codec != CODEC_ZSTD {
            return Err(FormatError::new("geocoder patch chunk codec unsupported"));
        }
        if chunk.raw_len > MAX_CHUNK_RAW_LEN {
            return Err(FormatError::new("geocoder patch chunk raw_len too large"));
        }
        if chunk.bytes.len() > MAX_CHUNK_BYTES {
            return Err(FormatError::new("geocoder patch chunk too large"));
        }
        if sha256(&chunk.bytes) != chunk.sha256 {
            return Err(FormatError::new("geocoder patch chunk sha256 mismatch"));
        }
    }
    let mut delete_keys = deletes.to_vec();
    delete_keys.sort_unstable();
    if delete_keys.windows(2).any(|w| w[0] == w[1]) {
        return Err(FormatError::new("duplicate geocoder patch delete key"));
    }
    for (section, ordinal) in &delete_keys {
        if *section > GEOCODER_SECTION_HEADER {
            return Err(FormatError::new(
                "geocoder patch delete section out of range",
            ));
        }
        if keys.binary_search(&(*section, *ordinal)).is_ok() {
            return Err(FormatError::new("geocoder chunk is both put and deleted"));
        }
    }
    Ok(())
}

fn validate_geocoder_row_ops(
    puts: &[GeocoderRecord],
    deletes: &[(GeocoderRecordKind, u64)],
) -> Result<(), FormatError> {
    if puts.len() > MAX_PATCH_OPS || deletes.len() > MAX_PATCH_OPS {
        return Err(FormatError::new("too many geocoder row patch operations"));
    }
    let mut put_keys: Vec<(u8, u64)> = puts.iter().map(|r| (r.kind.as_u8(), r.key)).collect();
    put_keys.sort_unstable();
    if put_keys.windows(2).any(|w| w[0] == w[1]) {
        return Err(FormatError::new("duplicate geocoder row put key"));
    }
    for record in puts {
        if record.payload.is_empty() || record.payload.len() > MAX_RECORD_LEN {
            return Err(FormatError::new("geocoder row payload length out of range"));
        }
    }
    let mut delete_keys: Vec<(u8, u64)> = deletes
        .iter()
        .map(|(kind, key)| (kind.as_u8(), *key))
        .collect();
    delete_keys.sort_unstable();
    if delete_keys.windows(2).any(|w| w[0] == w[1]) {
        return Err(FormatError::new("duplicate geocoder row delete key"));
    }
    let mut i = 0usize;
    let mut j = 0usize;
    while i < put_keys.len() && j < delete_keys.len() {
        match put_keys[i].cmp(&delete_keys[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                return Err(FormatError::new("geocoder row key is both put and deleted"))
            }
        }
    }
    Ok(())
}

impl Patch {
    /// Verify the target image metadata is self-consistent (metadata hash,
    /// component roots, counts, and target image root).
    pub fn verify_target_metadata(&self) -> Result<(), FormatError> {
        if self.region.len() > u16::MAX as usize || self.version.len() > u16::MAX as usize {
            return Err(FormatError::new("patch region or version too long"));
        }
        if self.metadata.len() > MAX_METADATA_LEN {
            return Err(FormatError::new("patch metadata too large"));
        }
        if sha256(&self.metadata) != self.metadata_sha256 {
            return Err(FormatError::new("patch metadata sha256 mismatch"));
        }
        if self.tiles_count > MAX_PATCH_OPS as u64
            || self.router_chunks_count > MAX_PATCH_OPS as u64
            || self.geocoder_chunks_count > MAX_PATCH_OPS as u64
        {
            return Err(FormatError::new("patch target count out of range"));
        }
        if self.geocoder_bin_len > MAX_GEOCODER_BIN_LEN {
            return Err(FormatError::new("patch geocoder_bin_len out of range"));
        }
        if self.geocoder_pack_len > MAX_GEOCODER_PACK_LEN {
            return Err(FormatError::new("patch geocoder_pack_len out of range"));
        }
        let pack_counts = &self.geocoder_pack_counts;
        let pack_total = pack_counts
            .place
            .checked_add(pack_counts.alias)
            .and_then(|v| v.checked_add(pack_counts.street))
            .and_then(|v| v.checked_add(pack_counts.house))
            .ok_or_else(|| FormatError::new("patch geocoder pack count overflow"))?;
        if pack_counts.place > MAX_PATCH_OPS as u64
            || pack_counts.alias > MAX_PATCH_OPS as u64
            || pack_counts.street > MAX_PATCH_OPS as u64
            || pack_counts.house > MAX_PATCH_OPS as u64
            || pack_total > MAX_PATCH_OPS as u64
        {
            return Err(FormatError::new("patch geocoder pack count out of range"));
        }
        if self.router_chunks_count != 1 {
            return Err(FormatError::new(
                "row-pack patch requires exactly one router chunk",
            ));
        }
        if self.router_chunk_section == 0 || self.router_chunk_section > 6 {
            return Err(FormatError::new("patch router chunk section out of range"));
        }
        if self.router_chunk_codec != CODEC_RAW {
            return Err(FormatError::new("patch router chunk must use raw codec"));
        }
        let expected = compute_image_root_from_parts(
            &self.tile_root,
            &self.router_root,
            &self.geocoder_root,
            &self.metadata_sha256,
            &self.region,
            &self.version,
        )?;
        if expected != self.target_root {
            return Err(FormatError::new("patch target image root mismatch"));
        }
        Ok(())
    }

    fn validate(&self) -> Result<(), FormatError> {
        self.verify_target_metadata()?;
        validate_router_keys(&self.puts, &self.deletes)?;
        if !self.tile_patches.is_empty() {
            if !self.tile_puts.is_empty() {
                return Err(FormatError::new(
                    "patch cannot contain both tile_puts and tile_patches",
                ));
            }
            validate_tile_patches(&self.tile_patches, &self.tile_deletes)?;
        } else {
            validate_tile_ops(&self.tile_puts, &self.tile_deletes)?;
        }
        validate_geocoder_ops(&self.geocoder_put_chunks, &self.geocoder_delete_chunks)?;
        if !self.geocoder_row_patches.is_empty() {
            if !self.geocoder_puts.is_empty() {
                return Err(FormatError::new(
                    "patch cannot contain both geocoder_puts and geocoder_row_patches",
                ));
            }
            validate_geocoder_row_patches(&self.geocoder_row_patches, &self.geocoder_deletes)?;
        } else {
            validate_geocoder_row_ops(&self.geocoder_puts, &self.geocoder_deletes)?;
        }
        if self.puts.len() > MAX_PATCH_OPS || self.deletes.len() > MAX_PATCH_OPS {
            return Err(FormatError::new("too many router patch operations"));
        }
        Ok(())
    }
}

/// Encode a patch deterministically with full 64-bit row references so it can
/// be decoded without a target key context.
pub fn encode_patch(patch: &Patch) -> Result<Vec<u8>, FormatError> {
    encode_patch_internal(patch, None)
}

/// Encode a patch with compact 24-bit stable row references resolved through
/// the target record key context. Row contents stay self-describing; only
/// cross-record reference ids require the target key set on apply.
pub fn encode_patch_with_context(
    patch: &Patch,
    ctx: &RowRefContext,
) -> Result<Vec<u8>, FormatError> {
    encode_patch_internal(patch, Some(ctx))
}

fn encode_patch_internal(
    patch: &Patch,
    ctx: Option<&RowRefContext>,
) -> Result<Vec<u8>, FormatError> {
    patch.validate()?;
    if !patch.tile_patches.is_empty() || !patch.geocoder_row_patches.is_empty() {
        return Err(FormatError::new(
            "structured tile/geocoder rows require encode_patch_v4",
        ));
    }
    let body = build_body(patch, ctx, None, None, None)?;
    let region = patch.region.as_bytes();
    let version = patch.version.as_bytes();
    let flags = if ctx.is_some() {
        PATCH_FLAG_COMPACT_ROWS
    } else {
        0
    };
    let mut out = Vec::with_capacity(FIXED_HEADER_LEN + region.len() + version.len() + body.len());
    write_fixed_header(&mut out, patch, PATCH_VERSION, flags);
    debug_assert_eq!(out.len(), FIXED_HEADER_LEN);
    out.extend_from_slice(region);
    out.extend_from_slice(version);
    out.extend_from_slice(&body);
    Ok(out)
}

fn write_fixed_header(out: &mut Vec<u8>, patch: &Patch, version: u32, flags: u32) {
    let region_len = patch.region.len() as u16;
    let version_len = patch.version.len() as u16;
    out.extend_from_slice(PATCH_MAGIC);
    out.extend_from_slice(&version.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&patch.source_root.unwrap_or([0u8; 32]));
    out.extend_from_slice(&patch.source_records_root.unwrap_or([0u8; 32]));
    out.extend_from_slice(&patch.target_root);
    out.extend_from_slice(&patch.tile_root);
    out.extend_from_slice(&patch.router_root);
    out.extend_from_slice(&patch.geocoder_root);
    out.extend_from_slice(&patch.metadata_sha256);
    out.extend_from_slice(&patch.router_records_root);
    out.extend_from_slice(&patch.router_pack_sha256);
    out.extend_from_slice(&patch.geocoder_bin_sha256);
    for value in counts_array(&patch.target_counts) {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out.extend_from_slice(&patch.tiles_count.to_le_bytes());
    out.extend_from_slice(&patch.router_chunks_count.to_le_bytes());
    out.extend_from_slice(&patch.geocoder_chunks_count.to_le_bytes());
    out.extend_from_slice(&patch.geocoder_bin_len.to_le_bytes());
    out.extend_from_slice(&patch.router_chunk_id.to_le_bytes());
    out.push(patch.router_chunk_section);
    out.extend_from_slice(&patch.router_chunk_ordinal.to_le_bytes());
    out.push(patch.router_chunk_codec);
    out.extend_from_slice(&region_len.to_le_bytes());
    out.extend_from_slice(&version_len.to_le_bytes());
    out.extend_from_slice(&(patch.metadata.len() as u64).to_le_bytes());
    out.extend_from_slice(&patch.geocoder_pack_root);
    out.extend_from_slice(&patch.geocoder_pack_sha256);
    out.extend_from_slice(&patch.geocoder_pack_index_sha256);
    out.extend_from_slice(&patch.geocoder_pack_len.to_le_bytes());
    out.extend_from_slice(&patch.geocoder_pack_counts.place.to_le_bytes());
    out.extend_from_slice(&patch.geocoder_pack_counts.alias.to_le_bytes());
    out.extend_from_slice(&patch.geocoder_pack_counts.street.to_le_bytes());
    out.extend_from_slice(&patch.geocoder_pack_counts.house.to_le_bytes());
}

fn build_body(
    patch: &Patch,
    ctx: Option<&RowRefContext>,
    tile_patches: Option<&[&TilePatch]>,
    geocoder_wires: Option<&[&GeocoderRowPatch]>,
    router_wires: Option<&[&RouterRowPatch]>,
) -> Result<Vec<u8>, FormatError> {
    let mut puts: Vec<&RawRecord> = patch.puts.iter().collect();
    puts.sort_by_key(|r| (r.kind as u8, r.key));
    let mut deletes: Vec<(RecordKind, u64)> = patch.deletes.clone();
    deletes.sort_by_key(|(kind, key)| (*kind as u8, *key));
    let mut tile_puts: Vec<&(TileKey, Vec<u8>)> = patch.tile_puts.iter().collect();
    tile_puts.sort_by_key(|(key, _)| *key);
    let tile_wires: Vec<&TilePatch> = match tile_patches {
        Some(tiles) => {
            let mut v = tiles.to_vec();
            v.sort_by_key(|p| p.key);
            v
        }
        None => Vec::new(),
    };
    let mut tile_deletes = patch.tile_deletes.clone();
    tile_deletes.sort_unstable();
    let mut geocoder_puts: Vec<&ComponentChunk> = patch.geocoder_put_chunks.iter().collect();
    geocoder_puts.sort_by_key(|c| (c.section, c.ordinal));
    let mut geocoder_deletes = patch.geocoder_delete_chunks.clone();
    geocoder_deletes.sort_unstable();
    let mut geocoder_row_puts: Vec<&GeocoderRecord> = patch.geocoder_puts.iter().collect();
    geocoder_row_puts.sort_by_key(|r| (r.kind.as_u8(), r.key));
    let geocoder_wire_rows: Vec<&GeocoderRowPatch> = match geocoder_wires {
        Some(rows) => {
            let mut v = rows.to_vec();
            v.sort_by_key(|r| (r.kind.as_u8(), r.key));
            v
        }
        None => Vec::new(),
    };
    let mut geocoder_row_deletes = patch.geocoder_deletes.clone();
    geocoder_row_deletes.sort_by_key(|(kind, key)| (kind.as_u8(), *key));

    let mut out = Vec::new();
    out.extend_from_slice(&patch.metadata);
    put_varint(&mut out, puts.len() as u64);
    put_varint(&mut out, deletes.len() as u64);
    put_varint(
        &mut out,
        if tile_patches.is_some() {
            tile_wires.len() as u64
        } else {
            tile_puts.len() as u64
        },
    );
    put_varint(&mut out, tile_deletes.len() as u64);
    put_varint(&mut out, geocoder_puts.len() as u64);
    put_varint(&mut out, geocoder_deletes.len() as u64);
    put_varint(
        &mut out,
        if geocoder_wires.is_some() {
            geocoder_wire_rows.len() as u64
        } else {
            geocoder_row_puts.len() as u64
        },
    );
    put_varint(&mut out, geocoder_row_deletes.len() as u64);
    if let Some(wires) = router_wires {
        let mut sorted: Vec<&RouterRowPatch> = wires.to_vec();
        sorted.sort_by_key(|r| (r.kind as u8, r.key));
        if sorted.len() != puts.len() {
            return Err(FormatError::new("patch router wire count mismatch"));
        }
        for wire in sorted {
            let kind = wire.kind as u8;
            if !(1..=6).contains(&kind)
                || (wire.mode != ROUTER_ROW_MODE_RAW && wire.mode != ROUTER_ROW_MODE_XOR)
            {
                return Err(FormatError::new("router row mode unsupported"));
            }
            out.push(kind | (wire.mode << 3));
            match wire.mode {
                ROUTER_ROW_MODE_RAW => {
                    if wire.data.len() != wire.new_len as usize
                        || wire.data.is_empty()
                        || wire.data.len() > MAX_RECORD_LEN
                    {
                        return Err(FormatError::new("router raw row length mismatch"));
                    }
                    put_varint(&mut out, wire.data.len() as u64);
                }
                ROUTER_ROW_MODE_XOR => {
                    if wire.new_len == 0
                        || wire.data.len() != wire.new_len as usize
                        || wire.data.len() > MAX_RECORD_LEN
                    {
                        return Err(FormatError::new("router XOR row length mismatch"));
                    }
                    out.extend_from_slice(&wire.key.to_le_bytes());
                    put_varint(&mut out, u64::from(wire.new_len));
                    put_varint(&mut out, wire.data.len() as u64);
                }
                _ => unreachable!(),
            }
            out.extend_from_slice(&wire.data);
        }
    } else {
        for record in puts {
            let row = match ctx {
                Some(ctx) => encode_row_with_context(record, ctx)?,
                None => encode_row(record)?,
            };
            if row.len() > MAX_RECORD_LEN {
                return Err(FormatError::new("patch row too long"));
            }
            put_varint(&mut out, row.len() as u64);
            out.extend_from_slice(&row);
        }
    }
    let mut delete_pos = 0usize;
    for kind in RecordKind::ALL {
        let start = delete_pos;
        while delete_pos < deletes.len() && deletes[delete_pos].0 == kind {
            delete_pos += 1;
        }
        let group = &deletes[start..delete_pos];
        put_varint(&mut out, group.len() as u64);
        if group.is_empty() {
            continue;
        }
        out.extend_from_slice(&group[0].1.to_le_bytes());
        let mut prev = group[0].1;
        for (_, key) in &group[1..] {
            let delta = key
                .checked_sub(prev)
                .filter(|d| *d != 0)
                .ok_or_else(|| FormatError::new("delete keys are not sorted"))?;
            put_varint(&mut out, delta);
            prev = *key;
        }
    }
    if tile_patches.is_some() {
        for tile in &tile_wires {
            out.push(tile.key.z);
            out.extend_from_slice(&tile.key.x.to_le_bytes());
            out.extend_from_slice(&tile.key.y.to_le_bytes());
            out.push(tile.codec);
            out.extend_from_slice(&tile.raw_len.to_le_bytes());
            out.extend_from_slice(&tile.sha256);
            let stored_len = u32::try_from(tile.stored.len())
                .map_err(|_| FormatError::new("patch tile stored length too long"))?;
            out.extend_from_slice(&stored_len.to_le_bytes());
            out.extend_from_slice(&tile.stored);
        }
    } else {
        for (key, bytes) in tile_puts {
            out.push(key.z);
            out.extend_from_slice(&key.x.to_le_bytes());
            out.extend_from_slice(&key.y.to_le_bytes());
            put_varint(&mut out, bytes.len() as u64);
            out.extend_from_slice(&sha256(bytes));
            out.extend_from_slice(bytes);
        }
    }
    for key in tile_deletes {
        out.push(key.z);
        out.extend_from_slice(&key.x.to_le_bytes());
        out.extend_from_slice(&key.y.to_le_bytes());
    }
    for chunk in geocoder_puts {
        out.extend_from_slice(&chunk.id.to_le_bytes());
        out.push(chunk.section);
        out.extend_from_slice(&chunk.ordinal.to_le_bytes());
        out.extend_from_slice(&chunk.raw_len.to_le_bytes());
        out.push(chunk.codec);
        out.extend_from_slice(&chunk.sha256);
        put_varint(&mut out, chunk.bytes.len() as u64);
        out.extend_from_slice(&chunk.bytes);
    }
    for (section, ordinal) in geocoder_deletes {
        out.push(section);
        out.extend_from_slice(&ordinal.to_le_bytes());
    }
    if geocoder_wires.is_some() {
        for row in &geocoder_wire_rows {
            out.push(row.kind.as_u8());
            out.extend_from_slice(&row.key.to_le_bytes());
            out.push(row.mode);
            match row.mode {
                GEOCODER_ROW_MODE_RAW => put_varint(&mut out, row.data.len() as u64),
                GEOCODER_ROW_MODE_XOR => {
                    put_varint(&mut out, u64::from(row.new_len));
                    put_varint(&mut out, row.data.len() as u64);
                }
                _ => return Err(FormatError::new("geocoder row mode unsupported")),
            }
            out.extend_from_slice(&row.data);
        }
    } else {
        for record in geocoder_row_puts {
            out.push(record.kind.as_u8());
            out.extend_from_slice(&record.key.to_le_bytes());
            put_varint(&mut out, record.payload.len() as u64);
            out.extend_from_slice(&record.payload);
        }
    }
    let mut row_delete_pos = 0usize;
    for kind in GeocoderRecordKind::ALL {
        let start = row_delete_pos;
        while row_delete_pos < geocoder_row_deletes.len()
            && geocoder_row_deletes[row_delete_pos].0 == kind
        {
            row_delete_pos += 1;
        }
        let group = &geocoder_row_deletes[start..row_delete_pos];
        put_varint(&mut out, group.len() as u64);
        if group.is_empty() {
            continue;
        }
        out.extend_from_slice(&group[0].1.to_le_bytes());
        let mut prev = group[0].1;
        for (_, key) in &group[1..] {
            let delta = key
                .checked_sub(prev)
                .filter(|d| *d != 0)
                .ok_or_else(|| FormatError::new("geocoder delete keys are not sorted"))?;
            put_varint(&mut out, delta);
            prev = *key;
        }
    }
    Ok(out)
}

/// Options for v4 (compressed body, structured tile puts, geocoder XOR rows).
#[derive(Clone, Copy, Default)]
pub struct PatchV4Options<'a> {
    /// Old tile payloads keyed by tile; present tiles use codec 2 (preset dict).
    pub old_tiles: Option<&'a BTreeMap<TileKey, Vec<u8>>>,
    /// Old `SCRGEO1` pack used to build XOR geocoder row deltas.
    pub old_geocoder_pack: Option<&'a [u8]>,
    /// Enable the per-row XOR mode byte (flag bit3) for geocoder row puts.
    pub geocoder_xor: bool,
    /// Old router row pack used to build XOR router row deltas (v5).
    pub old_router_pack: Option<&'a [u8]>,
    /// Enable per-row raw/XOR router row puts (v5).
    pub router_xor: bool,
}

/// Encode a v4 patch with full 64-bit row references and no old-data dictionaries.
pub fn encode_patch_v4(patch: &Patch) -> Result<Vec<u8>, FormatError> {
    encode_patch_v4_with_options(patch, None, &PatchV4Options::default())
}

/// Encode a v4 patch with compact row references resolved through `ctx`.
pub fn encode_patch_v4_with_context(
    patch: &Patch,
    ctx: &RowRefContext,
) -> Result<Vec<u8>, FormatError> {
    encode_patch_v4_with_options(patch, Some(ctx), &PatchV4Options::default())
}

/// Encode a v4 patch with optional compact row refs, tile preset dictionaries,
/// and geocoder row XOR deltas. The body is always raw-DEFLATE compressed at
/// level 9 (flag bit1); tile puts use the structured codec wire (flag bit2).
pub fn encode_patch_v4_with_options(
    patch: &Patch,
    ctx: Option<&RowRefContext>,
    opts: &PatchV4Options<'_>,
) -> Result<Vec<u8>, FormatError> {
    encode_patch_version_with_options(patch, ctx, opts, PATCH_VERSION_V4)
}

/// Encode a v5 patch with full 64-bit row references and no old-data dictionaries.
pub fn encode_patch_v5(patch: &Patch) -> Result<Vec<u8>, FormatError> {
    encode_patch_v5_with_options(patch, None, &PatchV4Options::default())
}

/// Encode a v5 patch with compact row references resolved through `ctx`.
pub fn encode_patch_v5_with_context(
    patch: &Patch,
    ctx: &RowRefContext,
) -> Result<Vec<u8>, FormatError> {
    encode_patch_v5_with_options(patch, Some(ctx), &PatchV4Options::default())
}

/// Encode a v5 patch with optional compact row refs, tile preset dictionaries,
/// geocoder XOR deltas, and router row XOR deltas against `old_router_pack`.
pub fn encode_patch_v5_with_options(
    patch: &Patch,
    ctx: Option<&RowRefContext>,
    opts: &PatchV4Options<'_>,
) -> Result<Vec<u8>, FormatError> {
    encode_patch_version_with_options(patch, ctx, opts, PATCH_VERSION_V5)
}

fn old_router_row_map(
    pack: &[u8],
) -> Result<std::collections::HashMap<(u8, u64), &[u8]>, FormatError> {
    let header = parse_row_pack_header(pack)?;
    let entries = row_pack_index(pack)?;
    let mut rows = std::collections::HashMap::with_capacity(entries.len());
    for entry in entries {
        let row = row_pack_row_bytes(pack, &header, &entry)?;
        if row_content_hash(row) != entry.content_hash {
            return Err(FormatError::new("base router row content hash mismatch"));
        }
        rows.insert((entry.kind as u8, entry.key), row);
    }
    Ok(rows)
}

fn encode_patch_version_with_options(
    patch: &Patch,
    ctx: Option<&RowRefContext>,
    opts: &PatchV4Options<'_>,
    version: u32,
) -> Result<Vec<u8>, FormatError> {
    patch.validate()?;

    let mut owned_tiles: Vec<TilePatch> = Vec::new();
    let tile_refs: Vec<&TilePatch> = if !patch.tile_patches.is_empty() {
        let mut refs: Vec<&TilePatch> = patch.tile_patches.iter().collect();
        refs.sort_by_key(|p| p.key);
        refs
    } else {
        let mut tile_puts: Vec<&(TileKey, Vec<u8>)> = patch.tile_puts.iter().collect();
        tile_puts.sort_by_key(|(key, _)| *key);
        owned_tiles.reserve(tile_puts.len());
        for (key, bytes) in tile_puts {
            let old = opts
                .old_tiles
                .and_then(|tiles| tiles.get(key))
                .map(Vec::as_slice);
            owned_tiles.push(encode_tile_put(*key, bytes, old)?);
        }
        owned_tiles.iter().collect()
    };

    let old_records: Option<Vec<GeocoderRecord>> = if opts.geocoder_xor
        && patch.geocoder_row_patches.is_empty()
        && !patch.geocoder_puts.is_empty()
    {
        match opts.old_geocoder_pack {
            Some(pack) => Some(decode_geocoder_row_pack(pack)?.0),
            None => None,
        }
    } else {
        None
    };
    let old_row_map: Option<std::collections::HashMap<(u8, u64), &[u8]>> =
        old_records.as_ref().map(|records| {
            records
                .iter()
                .map(|r| ((r.kind.as_u8(), r.key), r.payload.as_slice()))
                .collect()
        });

    let mut owned_rows: Vec<GeocoderRowPatch> = Vec::new();
    let row_wire_refs: Option<Vec<&GeocoderRowPatch>> = if !patch.geocoder_row_patches.is_empty() {
        let mut refs: Vec<&GeocoderRowPatch> = patch.geocoder_row_patches.iter().collect();
        refs.sort_by_key(|r| (r.kind.as_u8(), r.key));
        Some(refs)
    } else if opts.geocoder_xor {
        let mut puts: Vec<&GeocoderRecord> = patch.geocoder_puts.iter().collect();
        puts.sort_by_key(|r| (r.kind.as_u8(), r.key));
        owned_rows.reserve(puts.len());
        for record in puts {
            let old = old_row_map
                .as_ref()
                .and_then(|m| m.get(&(record.kind.as_u8(), record.key)).copied());
            if let Some(old) = old {
                let (new_len, delta) = encode_geocoder_row_xor(&record.payload, old)?;
                owned_rows.push(GeocoderRowPatch {
                    kind: record.kind,
                    key: record.key,
                    mode: GEOCODER_ROW_MODE_XOR,
                    new_len,
                    data: delta,
                });
            } else {
                let new_len = u32::try_from(record.payload.len())
                    .map_err(|_| FormatError::new("geocoder row payload too long"))?;
                owned_rows.push(GeocoderRowPatch {
                    kind: record.kind,
                    key: record.key,
                    mode: GEOCODER_ROW_MODE_RAW,
                    new_len,
                    data: record.payload.clone(),
                });
            }
        }
        owned_rows.sort_by_key(|r| (r.kind.as_u8(), r.key));
        Some(owned_rows.iter().collect())
    } else {
        None
    };

    let old_router_rows = if version == PATCH_VERSION_V5 && opts.router_xor {
        match opts.old_router_pack {
            Some(pack) => Some(old_router_row_map(pack)?),
            None => None,
        }
    } else {
        None
    };
    let mut owned_router_rows: Vec<RouterRowPatch> = Vec::new();
    let router_wire_refs: Option<Vec<&RouterRowPatch>> = if version == PATCH_VERSION_V5 {
        let mut puts: Vec<&RawRecord> = patch.puts.iter().collect();
        puts.sort_by_key(|r| (r.kind as u8, r.key));
        owned_router_rows.reserve(puts.len());
        for record in puts {
            let row = match ctx {
                Some(ctx) => encode_row_with_context(record, ctx)?,
                None => encode_row(record)?,
            };
            if row.is_empty() || row.len() > MAX_RECORD_LEN {
                return Err(FormatError::new("patch row too long"));
            }
            let new_len =
                u32::try_from(row.len()).map_err(|_| FormatError::new("patch row too long"))?;
            let old = old_router_rows
                .as_ref()
                .and_then(|rows| rows.get(&(record.kind as u8, record.key)).copied());
            if let Some(old) = old {
                let (_, delta) = encode_router_row_xor(&row, old)?;
                owned_router_rows.push(RouterRowPatch {
                    kind: record.kind,
                    key: record.key,
                    mode: ROUTER_ROW_MODE_XOR,
                    new_len,
                    data: delta,
                });
            } else {
                owned_router_rows.push(RouterRowPatch {
                    kind: record.kind,
                    key: record.key,
                    mode: ROUTER_ROW_MODE_RAW,
                    new_len,
                    data: row,
                });
            }
        }
        owned_router_rows.sort_by_key(|r| (r.kind as u8, r.key));
        Some(owned_router_rows.iter().collect())
    } else {
        None
    };

    let geocoder_xor_wire = row_wire_refs
        .as_ref()
        .map(|rows| !rows.is_empty())
        .unwrap_or(false);
    let mut flags = PATCH_FLAG_BODY_DEFLATE | PATCH_FLAG_TILE_CODEC;
    if ctx.is_some() {
        flags |= PATCH_FLAG_COMPACT_ROWS;
    }
    if geocoder_xor_wire {
        flags |= PATCH_FLAG_GEOCODER_XOR;
    }

    let body = build_body(
        patch,
        ctx,
        Some(&tile_refs),
        if geocoder_xor_wire {
            row_wire_refs.as_deref()
        } else {
            None
        },
        router_wire_refs.as_deref(),
    )?;
    let compressed = raw_deflate(TILE_DEFLATE_LEVEL, &body, None)?;
    let body_raw_len =
        u64::try_from(body.len()).map_err(|_| FormatError::new("patch body too long"))?;
    let body_comp_len =
        u64::try_from(compressed.len()).map_err(|_| FormatError::new("patch body too long"))?;
    let mut out = Vec::with_capacity(
        V4_FIXED_HEADER_LEN + patch.region.len() + patch.version.len() + compressed.len(),
    );
    write_fixed_header(&mut out, patch, version, flags);
    out.extend_from_slice(&body_raw_len.to_le_bytes());
    out.extend_from_slice(&body_comp_len.to_le_bytes());
    debug_assert_eq!(out.len(), V4_FIXED_HEADER_LEN);
    out.extend_from_slice(patch.region.as_bytes());
    out.extend_from_slice(patch.version.as_bytes());
    out.extend_from_slice(&compressed);
    Ok(out)
}

/// Encode one tile PUT (`encode_tile_put` helper mirrored by clients): picks
/// raw DEFLATE with an old-tile preset dictionary (codec 2), plain raw DEFLATE
/// (codec 1), or raw bytes (codec 0) when compression does not shrink.
pub fn encode_tile_put(
    key: TileKey,
    new_bytes: &[u8],
    old_tile: Option<&[u8]>,
) -> Result<TilePatch, FormatError> {
    if new_bytes.len() > MAX_TILE_PAYLOAD_LEN {
        return Err(FormatError::new("patch tile payload too large"));
    }
    let raw_len = u32::try_from(new_bytes.len())
        .map_err(|_| FormatError::new("patch tile payload too large"))?;
    let digest = sha256(new_bytes);
    let compressed = match old_tile {
        Some(old) if !old.is_empty() => raw_deflate(TILE_DEFLATE_LEVEL, new_bytes, Some(old))?,
        _ => raw_deflate(TILE_DEFLATE_LEVEL, new_bytes, None)?,
    };
    let use_dict = old_tile.map(|old| !old.is_empty()).unwrap_or(false);
    if compressed.len() < new_bytes.len() && compressed.len() <= MAX_TILE_PAYLOAD_LEN {
        Ok(TilePatch {
            key,
            codec: if use_dict {
                TILE_PUT_CODEC_DEFLATE_DICT
            } else {
                TILE_PUT_CODEC_DEFLATE
            },
            raw_len,
            sha256: digest,
            stored: compressed,
        })
    } else {
        Ok(TilePatch {
            key,
            codec: TILE_PUT_CODEC_RAW,
            raw_len,
            sha256: digest,
            stored: new_bytes.to_vec(),
        })
    }
}

/// Decode one tile PUT and verify its exact target length and SHA-256.
pub fn decode_tile_patch(
    stored: &[u8],
    codec: u8,
    raw_len: u32,
    expected_sha256: [u8; 32],
    old_tile: Option<&[u8]>,
) -> Result<Vec<u8>, FormatError> {
    if raw_len as usize > MAX_TILE_PAYLOAD_LEN {
        return Err(FormatError::new("patch tile raw_len too large"));
    }
    let raw = match codec {
        TILE_PUT_CODEC_RAW => {
            if stored.len() != raw_len as usize {
                return Err(FormatError::new("raw tile patch length mismatch"));
            }
            stored.to_vec()
        }
        TILE_PUT_CODEC_DEFLATE => raw_inflate(stored, raw_len as usize, None)?,
        TILE_PUT_CODEC_DEFLATE_DICT => {
            let old = old_tile
                .ok_or_else(|| FormatError::new("tile patch requires old tile dictionary"))?;
            raw_inflate(stored, raw_len as usize, Some(old))?
        }
        _ => return Err(FormatError::new("patch tile codec unsupported")),
    };
    if raw.len() != raw_len as usize {
        return Err(FormatError::new("patch tile raw length mismatch"));
    }
    if sha256(&raw) != expected_sha256 {
        return Err(FormatError::new("patch tile payload sha256 mismatch"));
    }
    Ok(raw)
}

/// Encode XOR delta row bytes for `new` against `old`: `new_len = new.len()`,
/// `delta_len = new_len`, and `delta[i] = new[i] ^ old.get(i).unwrap_or(0)`.
pub fn encode_geocoder_row_xor(new: &[u8], old: &[u8]) -> Result<(u32, Vec<u8>), FormatError> {
    if new.is_empty() || new.len() > MAX_RECORD_LEN {
        return Err(FormatError::new("geocoder row payload length out of range"));
    }
    if old.len() > MAX_RECORD_LEN {
        return Err(FormatError::new(
            "old geocoder row payload length out of range",
        ));
    }
    let new_len =
        u32::try_from(new.len()).map_err(|_| FormatError::new("geocoder row payload too long"))?;
    let delta = new
        .iter()
        .enumerate()
        .map(|(i, &byte)| byte ^ old.get(i).copied().unwrap_or(0))
        .collect();
    Ok((new_len, delta))
}

/// Reconstruct one v4 geocoder row PUT against the old row payload, requiring
/// the exact XOR delta length for mode 1.
pub fn decode_geocoder_row_patch(
    row: &GeocoderRowPatch,
    old_payload: Option<&[u8]>,
) -> Result<Vec<u8>, FormatError> {
    let new_len = row.new_len as usize;
    if new_len == 0 || new_len > MAX_RECORD_LEN {
        return Err(FormatError::new(
            "geocoder patch row payload length out of range",
        ));
    }
    match row.mode {
        GEOCODER_ROW_MODE_RAW => {
            if row.data.len() != new_len {
                return Err(FormatError::new("geocoder raw row length mismatch"));
            }
            Ok(row.data.clone())
        }
        GEOCODER_ROW_MODE_XOR => {
            let old =
                old_payload.ok_or_else(|| FormatError::new("geocoder XOR row requires old row"))?;
            if row.data.len() != new_len {
                return Err(FormatError::new("geocoder XOR row delta length mismatch"));
            }
            let mut out = Vec::with_capacity(new_len);
            for (i, byte) in row.data.iter().enumerate().take(new_len) {
                out.push(*byte ^ old.get(i).copied().unwrap_or(0));
            }
            Ok(out)
        }
        _ => Err(FormatError::new("geocoder row mode unsupported")),
    }
}

/// Encode XOR delta bytes for a router row (`new` compact row bytes against
/// `old` compact row bytes): `delta[i] = new[i] ^ old.get(i).unwrap_or(0)`.
pub fn encode_router_row_xor(new: &[u8], old: &[u8]) -> Result<(u32, Vec<u8>), FormatError> {
    if new.is_empty() || new.len() > MAX_RECORD_LEN {
        return Err(FormatError::new("router row length out of range"));
    }
    if old.len() > MAX_RECORD_LEN {
        return Err(FormatError::new("old router row length out of range"));
    }
    let new_len =
        u32::try_from(new.len()).map_err(|_| FormatError::new("router row payload too long"))?;
    let delta = new
        .iter()
        .enumerate()
        .map(|(i, &byte)| byte ^ old.get(i).copied().unwrap_or(0))
        .collect();
    Ok((new_len, delta))
}

/// Reconstruct one v5 router row PUT against the old compact row bytes.
pub fn decode_router_row_patch(
    row: &RouterRowPatch,
    old_row: Option<&[u8]>,
) -> Result<Vec<u8>, FormatError> {
    let new_len = row.new_len as usize;
    if new_len == 0 || new_len > MAX_RECORD_LEN {
        return Err(FormatError::new("router row payload length out of range"));
    }
    match row.mode {
        ROUTER_ROW_MODE_RAW => {
            if row.data.len() != new_len {
                return Err(FormatError::new("router raw row length mismatch"));
            }
            Ok(row.data.clone())
        }
        ROUTER_ROW_MODE_XOR => {
            let old = old_row.ok_or_else(|| FormatError::new("router XOR row requires old row"))?;
            if row.data.len() != new_len {
                return Err(FormatError::new("router XOR row delta length mismatch"));
            }
            let mut out = Vec::with_capacity(new_len);
            for (i, byte) in row.data.iter().enumerate().take(new_len) {
                out.push(*byte ^ old.get(i).copied().unwrap_or(0));
            }
            Ok(out)
        }
        _ => Err(FormatError::new("router row mode unsupported")),
    }
}

enum RouterPutWire {
    Raw {
        start: usize,
        end: usize,
    },
    Xor {
        kind: u8,
        key: u64,
        new_len: u32,
        start: usize,
        end: usize,
    },
}

enum ResolvedRow<'a> {
    Borrowed(&'a [u8]),
    Owned(Vec<u8>),
}

impl ResolvedRow<'_> {
    fn as_slice(&self) -> &[u8] {
        match self {
            ResolvedRow::Borrowed(bytes) => bytes,
            ResolvedRow::Owned(bytes) => bytes,
        }
    }
}

fn resolve_router_put_rows<'a>(
    puts: &[RouterPutWire],
    body: &'a [u8],
    old_rows: Option<&std::collections::HashMap<(u8, u64), Vec<u8>>>,
) -> Result<Vec<ResolvedRow<'a>>, FormatError> {
    let mut resolved = Vec::with_capacity(puts.len());
    for put in puts {
        match put {
            RouterPutWire::Raw { start, end } => {
                resolved.push(ResolvedRow::Borrowed(&body[*start..*end]));
            }
            RouterPutWire::Xor {
                kind,
                key,
                new_len,
                start,
                end,
            } => {
                let map = old_rows
                    .ok_or_else(|| FormatError::new("router XOR row requires base row pack"))?;
                let old = map.get(&(*kind, *key)).ok_or_else(|| {
                    FormatError::new(format!("router XOR row missing base kind={kind} key={key}"))
                })?;
                let delta = &body[*start..*end];
                let new_len = *new_len as usize;
                if delta.len() != new_len {
                    return Err(FormatError::new("router XOR row delta length mismatch"));
                }
                let mut row = Vec::with_capacity(new_len);
                for (i, &byte) in delta.iter().enumerate() {
                    row.push(byte ^ old.get(i).copied().unwrap_or(0));
                }
                resolved.push(ResolvedRow::Owned(row));
            }
        }
    }
    Ok(resolved)
}

fn router_put_needs_base(puts: &[RouterPutWire]) -> bool {
    puts.iter()
        .any(|put| matches!(put, RouterPutWire::Xor { .. }))
}

/// Decode a patch that uses full-reference rows without needing a target context.
pub fn decode_patch(data: &[u8]) -> Result<Patch, FormatError> {
    let wire = decode_patch_wire(data)?;
    if wire.compact_rows {
        return Err(FormatError::new(
            "compact patch rows require target context or base records",
        ));
    }
    let WirePatch {
        mut patch,
        router_puts,
        body,
        compact_rows: _,
    } = wire;
    let resolved = resolve_router_put_rows(&router_puts, body.as_slice(), None)?;
    let raw_puts: Vec<&[u8]> = resolved.iter().map(ResolvedRow::as_slice).collect();
    decode_put_rows(&mut patch, &raw_puts, &RowRefContext::default())?;
    patch.validate()?;
    Ok(patch)
}

/// Decode a patch (compact or full rows) using a known target record context.
pub fn decode_patch_with_context(data: &[u8], ctx: &RowRefContext) -> Result<Patch, FormatError> {
    let wire = decode_patch_wire(data)?;
    let WirePatch {
        mut patch,
        router_puts,
        body,
        compact_rows: _,
    } = wire;
    let resolved = resolve_router_put_rows(&router_puts, body.as_slice(), None)?;
    let raw_puts: Vec<&[u8]> = resolved.iter().map(ResolvedRow::as_slice).collect();
    decode_put_rows(&mut patch, &raw_puts, ctx)?;
    patch.validate()?;
    Ok(patch)
}

/// Decode a patch using the base record set to rebuild the target key context
/// (old keys minus deletes plus put keys derived from node/name/geometry/edge
/// row keys and edge from/to refs).
pub fn decode_patch_with_base(data: &[u8], base: &[RawRecord]) -> Result<Patch, FormatError> {
    let wire = decode_patch_wire(data)?;
    let WirePatch {
        mut patch,
        router_puts,
        body,
        compact_rows,
    } = wire;
    let old_rows = if router_put_needs_base(&router_puts) {
        let needed: std::collections::HashSet<(u8, u64)> = router_puts
            .iter()
            .filter_map(|put| match put {
                RouterPutWire::Xor { kind, key, .. } => Some((*kind, *key)),
                _ => None,
            })
            .collect();
        let base_ctx = RowRefContext::from_records(base);
        let mut rows = std::collections::HashMap::new();
        for record in base {
            let key = (record.kind as u8, record.key);
            if needed.contains(&key) {
                rows.insert(key, encode_row_with_context(record, &base_ctx)?);
            }
        }
        Some(rows)
    } else {
        None
    };
    let resolved = resolve_router_put_rows(&router_puts, body.as_slice(), old_rows.as_ref())?;
    let raw_puts: Vec<&[u8]> = resolved.iter().map(ResolvedRow::as_slice).collect();
    if !compact_rows {
        decode_put_rows(&mut patch, &raw_puts, &RowRefContext::default())?;
        patch.validate()?;
        return Ok(patch);
    }
    let mut base_keys: [std::collections::HashSet<u64>; 6] =
        std::array::from_fn(|_| std::collections::HashSet::new());
    for record in base {
        base_keys[record.kind.index()].insert(record.key);
    }
    for (kind, key) in &patch.deletes {
        base_keys[kind.index()].remove(key);
    }
    // Pass 1: explicit node put keys determine the target node context.
    let empty = RowRefContext::default();
    let mut node_puts = std::collections::HashSet::new();
    for row in &raw_puts {
        if row_kind(row)? == RecordKind::Node {
            let (_, key) = decode_row_key(row, &empty)?;
            node_puts.insert(key);
        }
    }
    base_keys[RecordKind::Node.index()].extend(node_puts);
    let node_keys: Vec<u64> = base_keys[RecordKind::Node.index()]
        .iter()
        .copied()
        .collect();
    let node_ctx = RowRefContext::from_keys(RecordKind::Node, &node_keys);
    // Pass 2: derive all put keys (edges resolve from/to through node_ctx).
    for row in &raw_puts {
        let kind = row_kind(row)?;
        let (key_kind, key) = match kind {
            RecordKind::Edge => decode_row_key(row, &node_ctx)?,
            _ => decode_row_key(row, &empty)?,
        };
        base_keys[key_kind.index()].insert(key);
    }
    let mut ctx = RowRefContext::new();
    for kind in [
        RecordKind::Node,
        RecordKind::Edge,
        RecordKind::Name,
        RecordKind::Geometry,
    ] {
        for &key in &base_keys[kind.index()] {
            ctx.insert(kind, key);
        }
    }
    decode_put_rows(&mut patch, &raw_puts, &ctx)?;
    patch.validate()?;
    Ok(patch)
}

/// Decode a patch using the base row pack index for compact-row key context,
/// returning the patch, decode context for the base pack, encode context for
/// the target pack, and the base record root.
pub fn decode_patch_with_base_row_pack(
    data: &[u8],
    base_pack: &[u8],
) -> Result<(Patch, RowRefContext, RowRefContext, [u8; 32]), FormatError> {
    decode_patch_with_base_row_pack_with_progress(data, base_pack, &mut |_, _| {})
}

/// Decode a compact/XOR row patch against a base row pack, reporting
/// `(processed_base_rows, total_base_rows)` while scanning the base pack.
pub fn decode_patch_with_base_row_pack_with_progress(
    data: &[u8],
    base_pack: &[u8],
    progress: &mut dyn FnMut(u64, u64),
) -> Result<(Patch, RowRefContext, RowRefContext, [u8; 32]), FormatError> {
    let wire = decode_patch_wire(data)?;
    let WirePatch {
        mut patch,
        router_puts,
        body,
        compact_rows,
    } = wire;
    let needed_xor: std::collections::HashSet<(u8, u64)> = router_puts
        .iter()
        .filter_map(|put| match put {
            RouterPutWire::Xor { kind, key, .. } => Some((*kind, *key)),
            _ => None,
        })
        .collect();
    let mut old_rows = std::collections::HashMap::new();
    let mut delete_keys: Vec<(u8, u64)> = patch
        .deletes
        .iter()
        .map(|(kind, key)| (*kind as u8, *key))
        .collect();
    delete_keys.sort_unstable();
    let mut base_iter = RowPackRowIter::new(base_pack)?;
    let base_root = base_iter.header().root_hash;
    let mut base_ctx = RowRefContext::new();
    let mut target_ctx = RowRefContext::new();
    let base_counts = base_iter.header().counts.clone();
    base_ctx.reserve_for_counts(&base_counts);
    target_ctx.reserve_for_counts(&base_counts);
    let base_total = base_iter.header().record_count;
    progress(0, base_total);
    let mut last_reported = 0u64;
    while let Some((entry, row)) = base_iter.next()? {
        base_ctx.insert(entry.kind, entry.key);
        if delete_keys
            .binary_search(&(entry.kind as u8, entry.key))
            .is_err()
        {
            target_ctx.insert(entry.kind, entry.key);
        }
        let key = (entry.kind as u8, entry.key);
        if needed_xor.contains(&key) {
            if row_content_hash(row) != entry.content_hash {
                return Err(FormatError::new("base router row content hash mismatch"));
            }
            old_rows.insert(key, row.to_vec());
        }
        if base_iter.seen.saturating_sub(last_reported) >= 4096 || base_iter.seen >= base_total {
            last_reported = base_iter.seen;
            progress(base_iter.seen, base_total);
        }
    }
    progress(base_total, base_total);
    let resolved = resolve_router_put_rows(
        &router_puts,
        body.as_slice(),
        if old_rows.is_empty() && !router_put_needs_base(&router_puts) {
            None
        } else {
            Some(&old_rows)
        },
    )?;
    let raw_puts: Vec<&[u8]> = resolved.iter().map(ResolvedRow::as_slice).collect();
    if compact_rows {
        let empty = RowRefContext::default();
        for row in &raw_puts {
            if row_kind(row)? == RecordKind::Node {
                let (_, key) = decode_row_key(row, &empty)?;
                target_ctx.insert(RecordKind::Node, key);
            }
        }
        for row in &raw_puts {
            let kind = row_kind(row)?;
            let (key_kind, key) = match kind {
                RecordKind::Edge => decode_row_key(row, &target_ctx)?,
                _ => decode_row_key(row, &empty)?,
            };
            target_ctx.insert(key_kind, key);
        }
        decode_put_rows(&mut patch, &raw_puts, &target_ctx)?;
    } else {
        decode_put_rows(&mut patch, &raw_puts, &RowRefContext::default())?;
    }
    for record in &patch.puts {
        target_ctx.insert(record.kind, record.key);
    }
    patch.validate()?;
    Ok((patch, base_ctx, target_ctx, base_root))
}

/// Stream-apply a router patch onto a base row pack file.
pub fn apply_patch_to_row_pack_file(
    base_pack: &[u8],
    patch: &Patch,
    base_ctx: &RowRefContext,
    target_ctx: &RowRefContext,
    out_path: &std::path::Path,
) -> Result<RowPackApplyResult, FormatError> {
    apply_patch_to_row_pack_file_with_progress(
        base_pack,
        patch,
        base_ctx,
        target_ctx,
        out_path,
        &mut |_, _| {},
    )
}

/// Fast router-patch apply that copies unchanged base rows raw and encodes only
/// changed rows; verifies the resulting pack digest/root/counts against the patch.
pub fn apply_patch_to_row_pack_file_fast_with_progress(
    base_pack: &[u8],
    patch: &Patch,
    target_ctx: &RowRefContext,
    out_path: &std::path::Path,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<RowPackApplyResult, FormatError> {
    patch.validate()?;
    let result = apply_row_ops_to_row_pack_file_fast(
        base_pack,
        target_ctx,
        &patch.puts,
        &patch.deletes,
        patch.router_records_root,
        &patch.target_counts,
        out_path,
        progress,
    )?;
    if result.summary.root_hash != patch.router_records_root {
        return Err(FormatError::new("patch target row pack root mismatch"));
    }
    if result.summary.counts != patch.target_counts {
        return Err(FormatError::new("patch target row pack counts mismatch"));
    }
    if result.summary.file_sha256 != patch.router_pack_sha256 {
        return Err(FormatError::new("patch target row pack sha256 mismatch"));
    }
    let raw_len = u32::try_from(result.file_len)
        .map_err(|_| FormatError::new("target row pack too large"))?;
    let root = compute_chunk_component_root_single(
        ComponentKind::Router,
        patch.router_chunk_id,
        result.file_len,
        raw_len,
        patch.router_chunk_codec,
        patch.router_chunk_section,
        patch.router_chunk_ordinal,
        result.summary.file_sha256,
    )?;
    if root != patch.router_root {
        return Err(FormatError::new(
            "patch target router component root mismatch",
        ));
    }
    Ok(result)
}

/// Streaming router-patch apply with `(processed_base_rows, total_base_rows)` progress.
pub fn apply_patch_to_row_pack_file_with_progress(
    base_pack: &[u8],
    patch: &Patch,
    base_ctx: &RowRefContext,
    target_ctx: &RowRefContext,
    out_path: &std::path::Path,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<RowPackApplyResult, FormatError> {
    patch.validate()?;
    let result = apply_row_ops_to_row_pack_file_with_progress(
        base_pack,
        base_ctx,
        target_ctx,
        &patch.puts,
        &patch.deletes,
        patch.source_records_root,
        out_path,
        progress,
    )?;
    if result.summary.root_hash != patch.router_records_root {
        return Err(FormatError::new("patch target row pack root mismatch"));
    }
    if result.summary.counts != patch.target_counts {
        return Err(FormatError::new("patch target row pack counts mismatch"));
    }
    if result.summary.file_sha256 != patch.router_pack_sha256 {
        return Err(FormatError::new("patch target row pack sha256 mismatch"));
    }
    let raw_len = u32::try_from(result.file_len)
        .map_err(|_| FormatError::new("target row pack too large"))?;
    let root = compute_chunk_component_root_single(
        ComponentKind::Router,
        patch.router_chunk_id,
        result.file_len,
        raw_len,
        patch.router_chunk_codec,
        patch.router_chunk_section,
        patch.router_chunk_ordinal,
        result.summary.file_sha256,
    )?;
    if root != patch.router_root {
        return Err(FormatError::new(
            "patch target router component root mismatch",
        ));
    }
    Ok(result)
}

enum WireBody<'a> {
    Borrowed(&'a [u8]),
    Owned(Vec<u8>),
}

impl WireBody<'_> {
    fn as_slice(&self) -> &[u8] {
        match self {
            WireBody::Borrowed(bytes) => bytes,
            WireBody::Owned(bytes) => bytes,
        }
    }
}

struct WirePatch<'a> {
    patch: Patch,
    router_puts: Vec<RouterPutWire>,
    body: WireBody<'a>,
    compact_rows: bool,
}

fn decode_put_rows(
    patch: &mut Patch,
    raw_puts: &[&[u8]],
    ctx: &RowRefContext,
) -> Result<(), FormatError> {
    let mut puts = Vec::with_capacity(raw_puts.len());
    let mut prev_order: Option<(u8, u64)> = None;
    for row_bytes in raw_puts {
        let record = decode_row_with_context(row_bytes, ctx)?;
        let canonical = if row_uses_full_refs(row_bytes)? {
            encode_row(&record)?
        } else {
            encode_row_with_context(&record, ctx)?
        };
        if canonical != *row_bytes {
            return Err(FormatError::new("patch row is not canonically encoded"));
        }
        let order = (record.kind as u8, record.key);
        if let Some(prev) = prev_order {
            if order <= prev {
                return Err(FormatError::new("patch put rows are not strictly sorted"));
            }
        }
        prev_order = Some(order);
        puts.push(record);
    }
    patch.puts = puts;
    Ok(())
}

fn decode_patch_wire(data: &[u8]) -> Result<WirePatch<'_>, FormatError> {
    let mut c = Cursor::new(data);
    if c.take(8)? != PATCH_MAGIC {
        return Err(FormatError::new("invalid patch magic"));
    }
    let version = c.u32()?;
    if version != 2
        && version != PATCH_VERSION
        && version != PATCH_VERSION_V4
        && version != PATCH_VERSION_V5
    {
        return Err(FormatError::new("unsupported patch version"));
    }
    let flags = c.u32()?;
    let allowed_flags = if version >= PATCH_VERSION_V4 {
        PATCH_FLAG_COMPACT_ROWS
            | PATCH_FLAG_BODY_DEFLATE
            | PATCH_FLAG_TILE_CODEC
            | PATCH_FLAG_GEOCODER_XOR
    } else {
        PATCH_FLAG_COMPACT_ROWS
    };
    if flags & !allowed_flags != 0 {
        return Err(FormatError::new("patch flags unsupported for version"));
    }
    let compact_rows = flags & PATCH_FLAG_COMPACT_ROWS != 0;
    let source = c.bytes32()?;
    let source_root = (source != [0u8; 32]).then_some(source);
    let source_records = c.bytes32()?;
    let source_records_root = (source_records != [0u8; 32]).then_some(source_records);
    let target_root = c.bytes32()?;
    let tile_root = c.bytes32()?;
    let router_root = c.bytes32()?;
    let geocoder_root = c.bytes32()?;
    let metadata_sha256 = c.bytes32()?;
    let router_records_root = c.bytes32()?;
    let router_pack_sha256 = c.bytes32()?;
    let geocoder_bin_sha256 = c.bytes32()?;
    let mut counts = [0u64; 6];
    for slot in &mut counts {
        *slot = c.u64_le()?;
    }
    let target_counts = counts_from_array(counts);
    let tiles_count = c.u64_le()?;
    let router_chunks_count = c.u64_le()?;
    let geocoder_chunks_count = c.u64_le()?;
    let geocoder_bin_len = c.u64_le()?;
    let router_chunk_id = c.u64_le()?;
    let router_chunk_section = c.u8()?;
    let router_chunk_ordinal = c.u32()?;
    let router_chunk_codec = c.u8()?;
    let region_len = c.u16()? as usize;
    let version_len = c.u16()? as usize;
    let metadata_len = usize::try_from(c.u64_le()?)
        .map_err(|_| FormatError::new("patch metadata length too long"))?;
    if metadata_len > MAX_METADATA_LEN {
        return Err(FormatError::new("patch metadata too large"));
    }
    let (
        geocoder_pack_root,
        geocoder_pack_sha256,
        geocoder_pack_index_sha256,
        geocoder_pack_len,
        geocoder_pack_counts,
    ) = if version >= PATCH_VERSION {
        let root = c.bytes32()?;
        let sha = c.bytes32()?;
        let index_sha = c.bytes32()?;
        let len = c.u64_le()?;
        let counts = GeocoderRecordCounts {
            place: c.u64_le()?,
            alias: c.u64_le()?,
            street: c.u64_le()?,
            house: c.u64_le()?,
        };
        (root, sha, index_sha, len, counts)
    } else {
        (
            [0u8; 32],
            [0u8; 32],
            [0u8; 32],
            0u64,
            GeocoderRecordCounts::default(),
        )
    };
    let (body_raw_len, body_comp_len) = if version >= PATCH_VERSION_V4 {
        (c.u64_le()?, c.u64_le()?)
    } else {
        (0u64, 0u64)
    };
    let expected_header = match version {
        2 => V2_FIXED_HEADER_LEN,
        PATCH_VERSION => FIXED_HEADER_LEN,
        PATCH_VERSION_V4 | PATCH_VERSION_V5 => V4_FIXED_HEADER_LEN,
        _ => unreachable!(),
    };
    if c.pos != expected_header {
        return Err(FormatError::new("patch header length mismatch"));
    }
    let region = std::str::from_utf8(c.take(region_len)?)
        .map_err(|_| FormatError::new("patch region is not UTF-8"))?
        .to_string();
    let patch_version = std::str::from_utf8(c.take(version_len)?)
        .map_err(|_| FormatError::new("patch version is not UTF-8"))?
        .to_string();
    let partial = Patch {
        region,
        version: patch_version,
        source_root,
        source_records_root,
        target_root,
        tile_root,
        router_root,
        geocoder_root,
        metadata_sha256,
        router_records_root,
        router_pack_sha256,
        geocoder_bin_len,
        geocoder_bin_sha256,
        geocoder_pack_root,
        geocoder_pack_sha256,
        geocoder_pack_index_sha256,
        geocoder_pack_len,
        geocoder_pack_counts,
        target_counts,
        tiles_count,
        router_chunks_count,
        geocoder_chunks_count,
        router_chunk_id,
        router_chunk_section,
        router_chunk_ordinal,
        router_chunk_codec,
        metadata: Vec::new(),
        puts: Vec::new(),
        deletes: Vec::new(),
        tile_puts: Vec::new(),
        tile_patches: Vec::new(),
        tile_deletes: Vec::new(),
        geocoder_put_chunks: Vec::new(),
        geocoder_delete_chunks: Vec::new(),
        geocoder_puts: Vec::new(),
        geocoder_row_patches: Vec::new(),
        geocoder_deletes: Vec::new(),
    };
    if version >= PATCH_VERSION_V4 {
        let compressed_len = usize::try_from(body_comp_len)
            .map_err(|_| FormatError::new("patch body length too long"))?;
        let raw_len = usize::try_from(body_raw_len)
            .map_err(|_| FormatError::new("patch body length too long"))?;
        if compressed_len > MAX_PATCH_BODY_LEN || raw_len > MAX_PATCH_BODY_LEN {
            return Err(FormatError::new("patch body too large"));
        }
        if c.remaining() != compressed_len {
            return Err(FormatError::new("patch body length mismatch"));
        }
        let stored = c.take(compressed_len)?;
        let body = if flags & PATCH_FLAG_BODY_DEFLATE != 0 {
            let raw = raw_inflate(stored, raw_len, None)?;
            if raw.len() != raw_len {
                return Err(FormatError::new("patch body raw length mismatch"));
            }
            WireBody::Owned(raw)
        } else {
            if body_raw_len != body_comp_len {
                return Err(FormatError::new("uncompressed patch body length mismatch"));
            }
            WireBody::Borrowed(stored)
        };
        c.finish()?;
        let (patch, router_puts) =
            parse_patch_body(body.as_slice(), metadata_len, version, flags, partial)?;
        Ok(WirePatch {
            patch,
            router_puts,
            body,
            compact_rows,
        })
    } else {
        let body_slice = &data[c.pos..];
        let (patch, router_puts) =
            parse_patch_body(body_slice, metadata_len, version, flags, partial)?;
        Ok(WirePatch {
            patch,
            router_puts,
            body: WireBody::Borrowed(body_slice),
            compact_rows,
        })
    }
}

fn parse_patch_body(
    body: &[u8],
    metadata_len: usize,
    version: u32,
    flags: u32,
    mut patch: Patch,
) -> Result<(Patch, Vec<RouterPutWire>), FormatError> {
    let mut c = Cursor::new(body);
    if metadata_len > MAX_METADATA_LEN {
        return Err(FormatError::new("patch metadata too large"));
    }
    let metadata = c.take(metadata_len)?.to_vec();

    let put_count =
        usize::try_from(c.varint()?).map_err(|_| FormatError::new("patch put count too long"))?;
    let delete_count = usize::try_from(c.varint()?)
        .map_err(|_| FormatError::new("patch delete count too long"))?;
    let tile_put_count = usize::try_from(c.varint()?)
        .map_err(|_| FormatError::new("patch tile put count too long"))?;
    let tile_delete_count = usize::try_from(c.varint()?)
        .map_err(|_| FormatError::new("patch tile delete count too long"))?;
    let geocoder_put_count = usize::try_from(c.varint()?)
        .map_err(|_| FormatError::new("patch geocoder put count too long"))?;
    let geocoder_delete_count = usize::try_from(c.varint()?)
        .map_err(|_| FormatError::new("patch geocoder delete count too long"))?;
    let (geocoder_row_put_count, geocoder_row_delete_count) = if version >= PATCH_VERSION {
        (
            usize::try_from(c.varint()?)
                .map_err(|_| FormatError::new("patch geocoder row put count too long"))?,
            usize::try_from(c.varint()?)
                .map_err(|_| FormatError::new("patch geocoder row delete count too long"))?,
        )
    } else {
        (0usize, 0usize)
    };
    for count in [
        put_count,
        delete_count,
        tile_put_count,
        tile_delete_count,
        geocoder_put_count,
        geocoder_delete_count,
        geocoder_row_put_count,
        geocoder_row_delete_count,
    ] {
        if count > MAX_PATCH_OPS {
            return Err(FormatError::new("too many patch operations"));
        }
    }
    if put_count as u64 > c.remaining() as u64 {
        return Err(FormatError::new("patch put count exceeds payload"));
    }

    let mut router_puts = Vec::with_capacity(put_count.min(1024));
    if version == PATCH_VERSION_V5 {
        for _ in 0..put_count {
            let tag = c.u8()?;
            if tag & 0xF0 != 0 {
                return Err(FormatError::new("patch row tag reserved bits are set"));
            }
            let kind = tag & 0x07;
            if RecordKind::from_u8(kind).is_none() {
                return Err(FormatError::new("patch row kind out of range"));
            }
            let mode = (tag >> 3) & 1;
            match mode {
                ROUTER_ROW_MODE_RAW => {
                    let len = usize::try_from(c.varint()?)
                        .map_err(|_| FormatError::new("patch row length too long"))?;
                    if len == 0 || len > MAX_RECORD_LEN || len > c.remaining() {
                        return Err(FormatError::new("patch row length out of range"));
                    }
                    let start = c.pos;
                    let row = c.take(len)?;
                    if (row[0] & 0x80 != 0 && row[0] & 0x07 != RecordKind::Edge as u8)
                        || row[0] & 0x07 != kind
                    {
                        return Err(FormatError::new("patch row header is invalid"));
                    }
                    router_puts.push(RouterPutWire::Raw {
                        start,
                        end: start + len,
                    });
                }
                ROUTER_ROW_MODE_XOR => {
                    let key = c.u64_le()?;
                    let new_len = c.varint()?;
                    let delta_len = c.varint()?;
                    if new_len == 0 || new_len > MAX_RECORD_LEN as u64 {
                        return Err(FormatError::new("patch XOR row length out of range"));
                    }
                    if delta_len != new_len {
                        return Err(FormatError::new("patch XOR row length mismatch"));
                    }
                    let len = usize::try_from(delta_len)
                        .map_err(|_| FormatError::new("patch XOR row length too long"))?;
                    if len > c.remaining() {
                        return Err(FormatError::new("patch XOR row exceeds payload"));
                    }
                    let start = c.pos;
                    c.take(len)?;
                    router_puts.push(RouterPutWire::Xor {
                        kind,
                        key,
                        new_len: u32::try_from(new_len)
                            .map_err(|_| FormatError::new("patch row length too long"))?,
                        start,
                        end: start + len,
                    });
                }
                _ => return Err(FormatError::new("patch row mode unsupported")),
            }
        }
    } else {
        for _ in 0..put_count {
            let len = usize::try_from(c.varint()?)
                .map_err(|_| FormatError::new("patch row length too long"))?;
            if len == 0 || len > MAX_RECORD_LEN || len > c.remaining() {
                return Err(FormatError::new("patch row length out of range"));
            }
            let start = c.pos;
            c.take(len)?;
            router_puts.push(RouterPutWire::Raw {
                start,
                end: start + len,
            });
        }
    }

    let mut deletes = Vec::with_capacity(delete_count.min(1024));
    let mut deleted_total = 0usize;
    for kind in RecordKind::ALL {
        let count = usize::try_from(c.varint()?)
            .map_err(|_| FormatError::new("patch delete count too long"))?;
        if count > MAX_PATCH_OPS {
            return Err(FormatError::new("too many patch deletions in kind"));
        }
        if count == 0 {
            continue;
        }
        let min_bytes = 8u64
            .checked_add((count as u64).saturating_sub(1))
            .ok_or_else(|| FormatError::new("patch delete count overflow"))?;
        if min_bytes > c.remaining() as u64 {
            return Err(FormatError::new("patch delete count exceeds payload"));
        }
        let first = c.u64_le()?;
        deletes.push((kind, first));
        let mut prev = first;
        for _ in 1..count {
            let delta = c.varint()?;
            if delta == 0 {
                return Err(FormatError::new("duplicate patch delete key"));
            }
            prev = prev
                .checked_add(delta)
                .ok_or_else(|| FormatError::new("patch delete key overflow"))?;
            deletes.push((kind, prev));
        }
        deleted_total = deleted_total
            .checked_add(count)
            .ok_or_else(|| FormatError::new("patch delete count overflow"))?;
    }
    if deleted_total != delete_count {
        return Err(FormatError::new("patch delete count mismatch"));
    }

    let mut tile_puts = Vec::with_capacity(tile_put_count.min(1024));
    let mut tile_patches = Vec::new();
    let structured_tiles = version >= PATCH_VERSION_V4 && flags & PATCH_FLAG_TILE_CODEC != 0;
    let mut prev_tile: Option<TileKey> = None;
    if structured_tiles {
        tile_patches.reserve(tile_put_count.min(1024));
        for _ in 0..tile_put_count {
            if c.remaining() < 1 + 4 + 4 + 1 + 4 + 32 + 4 {
                return Err(FormatError::new("truncated patch tile put header"));
            }
            let z = c.u8()?;
            let x = c.u32()?;
            let y = c.u32()?;
            let codec = c.u8()?;
            if codec > TILE_PUT_CODEC_DEFLATE_DICT {
                return Err(FormatError::new("patch tile codec unsupported"));
            }
            let raw_len = c.u32()?;
            if raw_len as usize > MAX_TILE_PAYLOAD_LEN {
                return Err(FormatError::new("patch tile raw_len too large"));
            }
            let digest = c.bytes32()?;
            let stored_len = c.u32()? as usize;
            if stored_len > MAX_TILE_PAYLOAD_LEN || stored_len > c.remaining() {
                return Err(FormatError::new("patch tile length out of range"));
            }
            let stored = c.take(stored_len)?.to_vec();
            if codec == TILE_PUT_CODEC_RAW {
                if stored.len() != raw_len as usize {
                    return Err(FormatError::new("raw tile patch length mismatch"));
                }
                if sha256(&stored) != digest {
                    return Err(FormatError::new("patch tile payload sha256 mismatch"));
                }
            }
            let key = TileKey::new(z, x, y);
            if let Some(prev) = prev_tile {
                if key <= prev {
                    return Err(FormatError::new("patch tile puts are not strictly sorted"));
                }
            }
            prev_tile = Some(key);
            tile_patches.push(TilePatch {
                key,
                codec,
                raw_len,
                sha256: digest,
                stored,
            });
        }
    } else {
        tile_puts.reserve(tile_put_count.min(1024));
        for _ in 0..tile_put_count {
            if c.remaining() < 1 + 4 + 4 {
                return Err(FormatError::new("truncated patch tile put header"));
            }
            let z = c.u8()?;
            let x = c.u32()?;
            let y = c.u32()?;
            let len = usize::try_from(c.varint()?)
                .map_err(|_| FormatError::new("patch tile length too long"))?;
            if len > MAX_TILE_PAYLOAD_LEN || len > c.remaining() {
                return Err(FormatError::new("patch tile length out of range"));
            }
            let digest = c.bytes32()?;
            let bytes = c.take(len)?.to_vec();
            if sha256(&bytes) != digest {
                return Err(FormatError::new("patch tile payload sha256 mismatch"));
            }
            let key = TileKey::new(z, x, y);
            if let Some(prev) = prev_tile {
                if key <= prev {
                    return Err(FormatError::new("patch tile puts are not strictly sorted"));
                }
            }
            prev_tile = Some(key);
            tile_puts.push((key, bytes));
        }
    }
    let mut tile_deletes = Vec::with_capacity(tile_delete_count.min(1024));
    if (tile_delete_count as u64).saturating_mul(9) > c.remaining() as u64 {
        return Err(FormatError::new("patch tile deletes exceed payload"));
    }
    let mut prev_tile: Option<TileKey> = None;
    for _ in 0..tile_delete_count {
        let key = TileKey::new(c.u8()?, c.u32()?, c.u32()?);
        if let Some(prev) = prev_tile {
            if key <= prev {
                return Err(FormatError::new(
                    "patch tile deletes are not strictly sorted",
                ));
            }
        }
        prev_tile = Some(key);
        tile_deletes.push(key);
    }
    let mut geocoder_put_chunks = Vec::with_capacity(geocoder_put_count.min(1024));
    let mut prev_chunk: Option<(u8, u32)> = None;
    for _ in 0..geocoder_put_count {
        if c.remaining() < 8 + 1 + 4 + 4 + 1 + 32 {
            return Err(FormatError::new("truncated patch geocoder chunk header"));
        }
        let id = c.u64_le()?;
        let section = c.u8()?;
        let ordinal = c.u32()?;
        let raw_len = c.u32()?;
        let codec = c.u8()?;
        let digest = c.bytes32()?;
        let len = usize::try_from(c.varint()?)
            .map_err(|_| FormatError::new("geocoder chunk length too long"))?;
        if len > MAX_CHUNK_BYTES || len > c.remaining() {
            return Err(FormatError::new("geocoder chunk length out of range"));
        }
        let bytes = c.take(len)?.to_vec();
        if sha256(&bytes) != digest {
            return Err(FormatError::new("patch geocoder chunk sha256 mismatch"));
        }
        let key = (section, ordinal);
        if let Some(prev) = prev_chunk {
            if key <= prev {
                return Err(FormatError::new(
                    "patch geocoder puts are not strictly sorted",
                ));
            }
        }
        prev_chunk = Some(key);
        geocoder_put_chunks.push(ComponentChunk {
            id,
            bytes,
            raw_len,
            sha256: digest,
            codec,
            section,
            ordinal,
        });
    }
    let mut geocoder_delete_chunks = Vec::with_capacity(geocoder_delete_count.min(1024));
    if (geocoder_delete_count as u64).saturating_mul(5) > c.remaining() as u64 {
        return Err(FormatError::new("patch geocoder deletes exceed payload"));
    }
    let mut prev_key: Option<(u8, u32)> = None;
    for _ in 0..geocoder_delete_count {
        let key = (c.u8()?, c.u32()?);
        if let Some(prev) = prev_key {
            if key <= prev {
                return Err(FormatError::new(
                    "patch geocoder deletes are not strictly sorted",
                ));
            }
        }
        prev_key = Some(key);
        geocoder_delete_chunks.push(key);
    }
    let mut geocoder_puts = Vec::new();
    let mut geocoder_row_patches = Vec::new();
    let mut geocoder_deletes = Vec::new();
    if version >= PATCH_VERSION {
        if (geocoder_row_put_count as u64).saturating_mul(10) > c.remaining() as u64 {
            return Err(FormatError::new("patch geocoder row puts exceed payload"));
        }
        let xor_wire = version >= PATCH_VERSION_V4 && flags & PATCH_FLAG_GEOCODER_XOR != 0;
        let mut prev_row_put: Option<(u8, u64)> = None;
        if xor_wire {
            geocoder_row_patches.reserve(geocoder_row_put_count.min(1024));
            for _ in 0..geocoder_row_put_count {
                let kind_value = c.u8()?;
                let kind = GeocoderRecordKind::from_u8(kind_value)
                    .ok_or_else(|| FormatError::new("geocoder row put kind out of range"))?;
                let key = c.u64_le()?;
                let mode = c.u8()?;
                let (new_len, data) = match mode {
                    GEOCODER_ROW_MODE_RAW => {
                        let len = usize::try_from(c.varint()?)
                            .map_err(|_| FormatError::new("geocoder row put length too long"))?;
                        if len == 0 || len > MAX_RECORD_LEN || len > c.remaining() {
                            return Err(FormatError::new("geocoder row put length out of range"));
                        }
                        let data = c.take(len)?.to_vec();
                        let new_len = u32::try_from(len)
                            .map_err(|_| FormatError::new("geocoder row length too long"))?;
                        (new_len, data)
                    }
                    GEOCODER_ROW_MODE_XOR => {
                        let new_len = c.varint()?;
                        let delta_len = c.varint()?;
                        if new_len == 0 || new_len as usize > MAX_RECORD_LEN {
                            return Err(FormatError::new("geocoder row put length out of range"));
                        }
                        let delta_len = usize::try_from(delta_len)
                            .map_err(|_| FormatError::new("geocoder row delta too long"))?;
                        if delta_len != new_len as usize
                            || delta_len > MAX_RECORD_LEN
                            || delta_len > c.remaining()
                        {
                            return Err(FormatError::new("geocoder row delta length out of range"));
                        }
                        let data = c.take(delta_len)?.to_vec();
                        (
                            u32::try_from(new_len)
                                .map_err(|_| FormatError::new("geocoder row length too long"))?,
                            data,
                        )
                    }
                    _ => return Err(FormatError::new("geocoder row mode unsupported")),
                };
                let order = (kind_value, key);
                if let Some(prev) = prev_row_put {
                    if order <= prev {
                        return Err(FormatError::new(
                            "patch geocoder row puts are not strictly sorted",
                        ));
                    }
                }
                prev_row_put = Some(order);
                geocoder_row_patches.push(GeocoderRowPatch {
                    kind,
                    key,
                    mode,
                    new_len,
                    data,
                });
            }
        } else {
            geocoder_puts.reserve(geocoder_row_put_count.min(1024));
            for _ in 0..geocoder_row_put_count {
                let kind_value = c.u8()?;
                let kind = GeocoderRecordKind::from_u8(kind_value)
                    .ok_or_else(|| FormatError::new("geocoder row put kind out of range"))?;
                let key = c.u64_le()?;
                let len = usize::try_from(c.varint()?)
                    .map_err(|_| FormatError::new("geocoder row put length too long"))?;
                if len == 0 || len > MAX_RECORD_LEN || len > c.remaining() {
                    return Err(FormatError::new("geocoder row put length out of range"));
                }
                let payload = c.take(len)?.to_vec();
                let order = (kind_value, key);
                if let Some(prev) = prev_row_put {
                    if order <= prev {
                        return Err(FormatError::new(
                            "patch geocoder row puts are not strictly sorted",
                        ));
                    }
                }
                prev_row_put = Some(order);
                geocoder_puts.push(GeocoderRecord { kind, key, payload });
            }
        }
        geocoder_deletes.reserve(geocoder_row_delete_count.min(1024));
        let mut row_deleted_total = 0usize;
        for kind in GeocoderRecordKind::ALL {
            let count = usize::try_from(c.varint()?)
                .map_err(|_| FormatError::new("geocoder row delete count too long"))?;
            if count > MAX_PATCH_OPS {
                return Err(FormatError::new("too many geocoder row deletions in kind"));
            }
            if count == 0 {
                continue;
            }
            let min_bytes = 8u64
                .checked_add((count as u64).saturating_sub(1))
                .ok_or_else(|| FormatError::new("geocoder row delete count overflow"))?;
            if min_bytes > c.remaining() as u64 {
                return Err(FormatError::new(
                    "geocoder row delete count exceeds payload",
                ));
            }
            let first = c.u64_le()?;
            geocoder_deletes.push((kind, first));
            let mut prev = first;
            for _ in 1..count {
                let delta = c.varint()?;
                if delta == 0 {
                    return Err(FormatError::new("duplicate geocoder row delete key"));
                }
                prev = prev
                    .checked_add(delta)
                    .ok_or_else(|| FormatError::new("geocoder row delete key overflow"))?;
                geocoder_deletes.push((kind, prev));
            }
            row_deleted_total = row_deleted_total
                .checked_add(count)
                .ok_or_else(|| FormatError::new("geocoder row delete count overflow"))?;
        }
        if row_deleted_total != geocoder_row_delete_count {
            return Err(FormatError::new("geocoder row delete count mismatch"));
        }
    }
    c.finish()?;
    patch.metadata = metadata;
    patch.deletes = deletes;
    patch.tile_puts = tile_puts;
    patch.tile_patches = tile_patches;
    patch.tile_deletes = tile_deletes;
    patch.geocoder_put_chunks = geocoder_put_chunks;
    patch.geocoder_delete_chunks = geocoder_delete_chunks;
    patch.geocoder_puts = geocoder_puts;
    patch.geocoder_row_patches = geocoder_row_patches;
    patch.geocoder_deletes = geocoder_deletes;
    Ok((patch, router_puts))
}

/// Build a direct router-only patch between any two record sets. Container
/// metadata is a valid synthetic image with empty tiles/geocoder and one raw
/// router chunk (`id=1, section=1, ordinal=0`); a full patch builder overrides
/// those fields for a real map release.
pub fn diff_patch(
    old: &[RawRecord],
    new: &[RawRecord],
    region: impl Into<String>,
    version: impl Into<String>,
) -> Result<Patch, FormatError> {
    let region = region.into();
    let version = version.into();
    let mut old_sorted = old.to_vec();
    sort_records(&mut old_sorted);
    let mut new_sorted = new.to_vec();
    sort_records(&mut new_sorted);
    let source_records_root = root_hash(&old_sorted)?;
    let router_records_root = root_hash(&new_sorted)?;
    let target_counts = RecordCounts::from_records(&new_sorted);
    let mut puts = Vec::new();
    let mut deletes = Vec::new();
    let mut i = 0usize;
    let mut j = 0usize;
    while i < old_sorted.len() || j < new_sorted.len() {
        let old_key = old_sorted.get(i).map(|r| (r.kind as u8, r.key));
        let new_key = new_sorted.get(j).map(|r| (r.kind as u8, r.key));
        match (old_key, new_key) {
            (Some(a), Some(b)) if a == b => {
                if old_sorted[i].payload != new_sorted[j].payload {
                    puts.push(new_sorted[j].clone());
                }
                i += 1;
                j += 1;
            }
            (Some(a), Some(b)) if a < b => {
                deletes.push((old_sorted[i].kind, old_sorted[i].key));
                i += 1;
            }
            (Some(_), Some(_)) => {
                puts.push(new_sorted[j].clone());
                j += 1;
            }
            (Some(_), None) => {
                deletes.push((old_sorted[i].kind, old_sorted[i].key));
                i += 1;
            }
            (None, Some(_)) => {
                puts.push(new_sorted[j].clone());
                j += 1;
            }
            (None, None) => break,
        }
    }
    let target_pack = encode_row_pack(&new_sorted)?;
    let router_pack_sha256 = sha256(&target_pack);
    let raw_len = u32::try_from(target_pack.len())
        .map_err(|_| FormatError::new("target row pack too large"))?;
    let router_chunk = ComponentChunk {
        id: 1,
        bytes: target_pack,
        raw_len,
        sha256: router_pack_sha256,
        codec: CODEC_RAW,
        section: 1,
        ordinal: 0,
    };
    let router_root = compute_chunk_component_root(ComponentKind::Router, &[router_chunk])?;
    let tile_root = compute_tile_component_root(&[])?;
    let geocoder_root = compute_chunk_component_root(ComponentKind::Geocoder, &[])?;
    let metadata = Vec::new();
    let metadata_sha256 = sha256(&metadata);
    let geocoder_bin_sha256 = sha256(&[]);
    let target_root = compute_image_root_from_parts(
        &tile_root,
        &router_root,
        &geocoder_root,
        &metadata_sha256,
        &region,
        &version,
    )?;
    Ok(Patch {
        region,
        version,
        source_root: None,
        source_records_root: Some(source_records_root),
        target_root,
        tile_root,
        router_root,
        geocoder_root,
        metadata_sha256,
        router_records_root,
        router_pack_sha256,
        geocoder_bin_len: 0,
        geocoder_bin_sha256,
        geocoder_pack_root: [0u8; 32],
        geocoder_pack_sha256: [0u8; 32],
        geocoder_pack_index_sha256: [0u8; 32],
        geocoder_pack_len: 0,
        geocoder_pack_counts: GeocoderRecordCounts::default(),
        target_counts,
        tiles_count: 0,
        router_chunks_count: 1,
        geocoder_chunks_count: 0,
        router_chunk_id: 1,
        router_chunk_section: 1,
        router_chunk_ordinal: 0,
        router_chunk_codec: CODEC_RAW,
        metadata,
        puts,
        deletes,
        tile_puts: Vec::new(),
        tile_patches: Vec::new(),
        tile_deletes: Vec::new(),
        geocoder_put_chunks: Vec::new(),
        geocoder_delete_chunks: Vec::new(),
        geocoder_puts: Vec::new(),
        geocoder_row_patches: Vec::new(),
        geocoder_deletes: Vec::new(),
    })
}

/// Apply router row operations to a record set and verify target record root/counts.
pub fn apply_patch(base: &[RawRecord], patch: &Patch) -> Result<Vec<RawRecord>, FormatError> {
    patch.validate()?;
    let mut base_sorted = base.to_vec();
    sort_records(&mut base_sorted);
    let base_root = root_hash(&base_sorted)?;
    if let Some(source) = patch.source_records_root {
        if base_root != source {
            return Err(FormatError::new("patch source record root mismatch"));
        }
    }
    let mut map: BTreeMap<(u8, u64), RawRecord> = BTreeMap::new();
    for record in base_sorted {
        map.insert((record.kind as u8, record.key), record);
    }
    for (kind, key) in &patch.deletes {
        if map.remove(&(*kind as u8, *key)).is_none() {
            return Err(FormatError::new(format!(
                "patch deletes missing record kind={} key={}",
                *kind as u8, *key
            )));
        }
    }
    for record in &patch.puts {
        map.insert((record.kind as u8, record.key), record.clone());
    }
    let result: Vec<RawRecord> = map.into_values().collect();
    let result_root = root_hash(&result)?;
    if result_root != patch.router_records_root {
        return Err(FormatError::new("patch target record root mismatch"));
    }
    if RecordCounts::from_records(&result) != patch.target_counts {
        return Err(FormatError::new("patch target record counts mismatch"));
    }
    Ok(result)
}

/// Apply router row operations to a base row pack and verify the target row
/// pack hash, record root, counts, and single-chunk SCMAP router component root.
pub fn apply_patch_to_row_pack(base_pack: &[u8], patch: &Patch) -> Result<Vec<u8>, FormatError> {
    patch.validate()?;
    let (base_records, _base_summary) = decode_row_pack(base_pack)?;
    let target_records = apply_patch(&base_records, patch)?;
    let target_pack = encode_row_pack(&target_records)?;
    let summary = row_pack_summary(&target_pack)?;
    if summary.root_hash != patch.router_records_root {
        return Err(FormatError::new("patch target row pack root mismatch"));
    }
    if summary.counts != patch.target_counts {
        return Err(FormatError::new("patch target row pack counts mismatch"));
    }
    if summary.file_sha256 != patch.router_pack_sha256 {
        return Err(FormatError::new("patch target row pack sha256 mismatch"));
    }
    let raw_len = u32::try_from(target_pack.len())
        .map_err(|_| FormatError::new("target row pack too large"))?;
    let chunk = ComponentChunk {
        id: patch.router_chunk_id,
        bytes: target_pack.clone(),
        raw_len,
        sha256: summary.file_sha256,
        codec: patch.router_chunk_codec,
        section: patch.router_chunk_section,
        ordinal: patch.router_chunk_ordinal,
    };
    let router_root = compute_chunk_component_root(ComponentKind::Router, &[chunk])?;
    if router_root != patch.router_root {
        return Err(FormatError::new(
            "patch target router component root mismatch",
        ));
    }
    Ok(target_pack)
}

/// Apply geocoder chunk puts/deletes to old chunks and verify target chunks,
/// reconstructed `geocoder.bin` length/hash, and geocoder component root.
pub fn apply_patch_to_geocoder_chunks(
    old: &[ComponentChunk],
    patch: &Patch,
) -> Result<(Vec<ComponentChunk>, Vec<u8>), FormatError> {
    patch.validate()?;
    let mut by_key: BTreeMap<(u8, u32), ComponentChunk> = BTreeMap::new();
    let mut ids: std::collections::HashMap<u64, (u8, u32)> = std::collections::HashMap::new();
    for chunk in old {
        let key = (chunk.section, chunk.ordinal);
        if by_key.insert(key, chunk.clone()).is_some() {
            return Err(FormatError::new("duplicate old geocoder chunk key"));
        }
        if ids.insert(chunk.id, key).is_some() {
            return Err(FormatError::new("duplicate old geocoder chunk id"));
        }
    }
    for (section, ordinal) in &patch.geocoder_delete_chunks {
        let key = (*section, *ordinal);
        let removed = by_key
            .remove(&key)
            .ok_or_else(|| FormatError::new("patch deletes missing geocoder chunk"))?;
        ids.remove(&removed.id);
    }
    for chunk in &patch.geocoder_put_chunks {
        let key = (chunk.section, chunk.ordinal);
        if let Some(previous) = by_key.get(&key) {
            ids.remove(&previous.id);
        }
        if ids.contains_key(&chunk.id) {
            return Err(FormatError::new("patch geocoder chunk id collision"));
        }
        ids.insert(chunk.id, key);
        by_key.insert(key, chunk.clone());
    }
    let chunks: Vec<ComponentChunk> = by_key.into_values().collect();
    if chunks.len() as u64 != patch.geocoder_chunks_count {
        return Err(FormatError::new(
            "patch target geocoder chunk count mismatch",
        ));
    }
    let bin = decode_geocoder_chunks(&chunks)?;
    if bin.len() as u64 != patch.geocoder_bin_len {
        return Err(FormatError::new(
            "patch target geocoder.bin length mismatch",
        ));
    }
    if sha256(&bin) != patch.geocoder_bin_sha256 {
        return Err(FormatError::new(
            "patch target geocoder.bin sha256 mismatch",
        ));
    }
    let root = compute_chunk_component_root(ComponentKind::Geocoder, &chunks)?;
    if root != patch.geocoder_root {
        return Err(FormatError::new(
            "patch target geocoder component root mismatch",
        ));
    }
    Ok((chunks, bin))
}

/// Fill a patch's geocoder row operations and target pack metadata from old/new
/// `SCRGEO1` packs. Callers still set the target image's `geocoder_root`,
/// `geocoder_bin_sha256`, and chunk metadata from the materialized SMGC bytes.
pub fn populate_geocoder_pack_patch(
    patch: &mut Patch,
    old_pack: &[u8],
    new_pack: &[u8],
) -> Result<GeocoderPackSummary, FormatError> {
    let diff = diff_geocoder_packs(old_pack, new_pack)?;
    patch.geocoder_pack_root = diff.new_summary.root_hash;
    patch.geocoder_pack_sha256 = diff.new_summary.file_sha256;
    patch.geocoder_pack_index_sha256 = diff.new_summary.index_sha256;
    patch.geocoder_pack_len = diff.new_summary.file_len;
    patch.geocoder_pack_counts = diff.new_summary.counts;
    patch.geocoder_puts = diff.puts;
    patch.geocoder_deletes = diff.deletes;
    Ok(diff.new_summary)
}

/// Apply geocoder row puts/deletes to a base `SCRGEO1` pack and verify the
/// target pack length, root, file SHA-256, index SHA-256, and row counts.
pub fn apply_patch_to_geocoder_pack(
    old_pack: &[u8],
    patch: &Patch,
) -> Result<Vec<u8>, FormatError> {
    patch.validate()?;
    let (base_records, base_summary) = decode_geocoder_row_pack(old_pack)?;
    let mut map: BTreeMap<(u8, u64), GeocoderRecord> = BTreeMap::new();
    for record in base_records {
        map.insert((record.kind.as_u8(), record.key), record);
    }
    for (kind, key) in &patch.geocoder_deletes {
        if map.remove(&(kind.as_u8(), *key)).is_none() {
            return Err(FormatError::new(format!(
                "patch deletes missing geocoder row kind={} key={}",
                kind.as_u8(),
                key
            )));
        }
    }
    if !patch.geocoder_row_patches.is_empty() {
        let mut rows: Vec<&GeocoderRowPatch> = patch.geocoder_row_patches.iter().collect();
        rows.sort_by_key(|r| (r.kind.as_u8(), r.key));
        for row in rows {
            let old_payload = map
                .get(&(row.kind.as_u8(), row.key))
                .map(|r| r.payload.as_slice());
            let payload = decode_geocoder_row_patch(row, old_payload)?;
            map.insert(
                (row.kind.as_u8(), row.key),
                GeocoderRecord {
                    kind: row.kind,
                    key: row.key,
                    payload,
                },
            );
        }
    } else {
        for record in &patch.geocoder_puts {
            map.insert((record.kind.as_u8(), record.key), record.clone());
        }
    }
    let records: Vec<GeocoderRecord> = map.into_values().collect();
    let config = GeocoderPackConfig {
        smgc_flags: base_summary.smgc_flags,
        smgc_reserved: base_summary.smgc_reserved,
    };
    let target_pack = encode_geocoder_row_pack(&records, &config)?;
    let summary = geocoder_pack_summary(&target_pack)?;
    if summary.counts != patch.geocoder_pack_counts {
        return Err(FormatError::new(
            "patch target geocoder pack counts mismatch",
        ));
    }
    if summary.file_len != patch.geocoder_pack_len {
        return Err(FormatError::new(
            "patch target geocoder pack length mismatch",
        ));
    }
    if summary.root_hash != patch.geocoder_pack_root {
        return Err(FormatError::new("patch target geocoder pack root mismatch"));
    }
    if summary.file_sha256 != patch.geocoder_pack_sha256 {
        return Err(FormatError::new(
            "patch target geocoder pack sha256 mismatch",
        ));
    }
    if summary.index_sha256 != patch.geocoder_pack_index_sha256 {
        return Err(FormatError::new(
            "patch target geocoder pack index sha256 mismatch",
        ));
    }
    Ok(target_pack)
}

/// Stream-apply a geocoder row patch onto a base `SCRGEO1` pack file.
/// Fast geocoder pack patch apply (raw-copy unchanged rows; verify target SHA).
pub fn apply_patch_to_geocoder_pack_file_fast(
    old_pack: &[u8],
    patch: &Patch,
    out_path: &std::path::Path,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<GeocoderPackSummary, FormatError> {
    patch.validate()?;
    let summary = apply_geocoder_row_ops_to_pack_file_fast(
        old_pack,
        &patch.geocoder_deletes,
        &patch.geocoder_row_patches,
        &patch.geocoder_puts,
        patch.geocoder_pack_root,
        &patch.geocoder_pack_counts,
        out_path,
        progress,
    )?;
    if summary.counts != patch.geocoder_pack_counts {
        return Err(FormatError::new(
            "patch target geocoder pack counts mismatch",
        ));
    }
    if summary.file_len != patch.geocoder_pack_len {
        return Err(FormatError::new(
            "patch target geocoder pack length mismatch",
        ));
    }
    if summary.root_hash != patch.geocoder_pack_root {
        return Err(FormatError::new("patch target geocoder pack root mismatch"));
    }
    if summary.file_sha256 != patch.geocoder_pack_sha256 {
        return Err(FormatError::new(
            "patch target geocoder pack sha256 mismatch",
        ));
    }
    if summary.index_sha256 != patch.geocoder_pack_index_sha256 {
        return Err(FormatError::new(
            "patch target geocoder pack index sha256 mismatch",
        ));
    }
    Ok(summary)
}

pub fn apply_patch_to_geocoder_pack_file(
    old_pack: &[u8],
    patch: &Patch,
    out_path: &std::path::Path,
) -> Result<GeocoderPackSummary, FormatError> {
    patch.validate()?;
    let summary = apply_geocoder_row_ops_to_pack_file(
        old_pack,
        &patch.geocoder_deletes,
        &patch.geocoder_row_patches,
        &patch.geocoder_puts,
        out_path,
    )?;
    if summary.counts != patch.geocoder_pack_counts {
        return Err(FormatError::new(
            "patch target geocoder pack counts mismatch",
        ));
    }
    if summary.file_len != patch.geocoder_pack_len {
        return Err(FormatError::new(
            "patch target geocoder pack length mismatch",
        ));
    }
    if summary.root_hash != patch.geocoder_pack_root {
        return Err(FormatError::new("patch target geocoder pack root mismatch"));
    }
    if summary.file_sha256 != patch.geocoder_pack_sha256 {
        return Err(FormatError::new(
            "patch target geocoder pack sha256 mismatch",
        ));
    }
    if summary.index_sha256 != patch.geocoder_pack_index_sha256 {
        return Err(FormatError::new(
            "patch target geocoder pack index sha256 mismatch",
        ));
    }
    Ok(summary)
}

/// Apply tile puts/deletes to a tile digest TOC and verify target tile root.
/// Payload bytes are handled by mapstore's MBTiles store; this helper validates
/// the target key set and SCMAP03 tile component root.
pub fn apply_patch_to_tile_digests(
    old: &BTreeMap<TileKey, [u8; 32]>,
    patch: &Patch,
) -> Result<BTreeMap<TileKey, [u8; 32]>, FormatError> {
    patch.validate()?;
    let mut digests = old.clone();
    for key in &patch.tile_deletes {
        if digests.remove(key).is_none() {
            return Err(FormatError::new("patch deletes missing tile key"));
        }
    }
    if !patch.tile_patches.is_empty() {
        for tile in &patch.tile_patches {
            if tile.codec == TILE_PUT_CODEC_DEFLATE_DICT {
                return Err(FormatError::new(
                    "tile patch requires old tile dictionary; use apply_patch_to_tile_digests_with_tiles",
                ));
            }
            let bytes = tile.decode(None)?;
            digests.insert(tile.key, sha256(&bytes));
        }
    } else {
        for (key, bytes) in &patch.tile_puts {
            digests.insert(*key, sha256(bytes));
        }
    }
    if digests.len() as u64 != patch.tiles_count {
        return Err(FormatError::new("patch target tile count mismatch"));
    }
    let entries: Vec<(TileKey, [u8; 32])> = digests.iter().map(|(k, d)| (*k, *d)).collect();
    let root = compute_tile_component_root(&entries)?;
    if root != patch.tile_root {
        return Err(FormatError::new(
            "patch target tile component root mismatch",
        ));
    }
    Ok(digests)
}

/// Apply tile puts/deletes while decoding every structured v4 tile patch with
/// old tile bytes from the active MBTiles store. Codec 2 requires the old tile.
pub fn apply_patch_to_tile_digests_with_tiles(
    old: &BTreeMap<TileKey, [u8; 32]>,
    old_tiles: &BTreeMap<TileKey, Vec<u8>>,
    patch: &Patch,
) -> Result<BTreeMap<TileKey, [u8; 32]>, FormatError> {
    patch.validate()?;
    let mut digests = old.clone();
    for key in &patch.tile_deletes {
        if digests.remove(key).is_none() {
            return Err(FormatError::new("patch deletes missing tile key"));
        }
    }
    if !patch.tile_patches.is_empty() {
        for tile in &patch.tile_patches {
            let old_tile = old_tiles.get(&tile.key).map(Vec::as_slice);
            let bytes = tile.decode(old_tile)?;
            digests.insert(tile.key, sha256(&bytes));
        }
    } else {
        for (key, bytes) in &patch.tile_puts {
            digests.insert(*key, sha256(bytes));
        }
    }
    if digests.len() as u64 != patch.tiles_count {
        return Err(FormatError::new("patch target tile count mismatch"));
    }
    let entries: Vec<(TileKey, [u8; 32])> = digests.iter().map(|(k, d)| (*k, *d)).collect();
    let root = compute_tile_component_root(&entries)?;
    if root != patch.tile_root {
        return Err(FormatError::new(
            "patch target tile component root mismatch",
        ));
    }
    Ok(digests)
}

/// Decode all tile PUT payloads (legacy raw or v4 wire) into target raw bytes.
pub fn decode_patch_tile_puts(
    patch: &Patch,
    old_tiles: &BTreeMap<TileKey, Vec<u8>>,
) -> Result<Vec<(TileKey, Vec<u8>)>, FormatError> {
    patch.validate()?;
    if !patch.tile_patches.is_empty() {
        let mut out = Vec::with_capacity(patch.tile_patches.len());
        for tile in &patch.tile_patches {
            let old_tile = old_tiles.get(&tile.key).map(Vec::as_slice);
            out.push((tile.key, tile.decode(old_tile)?));
        }
        Ok(out)
    } else {
        Ok(patch.tile_puts.clone())
    }
}

/// Build and encode a compact-ref patch directly between any two record sets.
pub fn diff_patch_bytes(
    old: &[RawRecord],
    new: &[RawRecord],
    region: impl Into<String>,
    version: impl Into<String>,
) -> Result<Vec<u8>, FormatError> {
    let patch = diff_patch(old, new, region, version)?;
    let ctx = RowRefContext::from_records(new);
    encode_patch_with_context(&patch, &ctx)
}

/// Decode a compact or full patch using the base records and apply its router
/// row operations, verifying the target record root and counts.
pub fn apply_patch_bytes(
    base: &[RawRecord],
    patch_bytes: &[u8],
) -> Result<Vec<RawRecord>, FormatError> {
    let patch = decode_patch_with_base(patch_bytes, base)?;
    apply_patch(base, &patch)
}

/// Decode a patch using the base row pack records and apply it to produce the
/// verified target row pack bytes.
pub fn apply_patch_bytes_to_row_pack(
    base_pack: &[u8],
    patch_bytes: &[u8],
) -> Result<Vec<u8>, FormatError> {
    let (base_records, _) = decode_row_pack(base_pack)?;
    let patch = decode_patch_with_base(patch_bytes, &base_records)?;
    apply_patch_to_row_pack(base_pack, &patch)
}

/// Write a patch file for phone-to-scooter transfer.
pub fn write_patch(path: &std::path::Path, patch: &Patch) -> Result<(), FormatError> {
    let bytes = encode_patch(patch)?;
    let mut file = std::fs::File::create(path)
        .map_err(|e| FormatError::new(format!("create patch {}: {e}", path.display())))?;
    file.write_all(&bytes)
        .map_err(|e| FormatError::new(format!("write patch {}: {e}", path.display())))?;
    Ok(())
}

const _: () = {
    assert!(FIXED_HEADER_LEN == 578);
};
