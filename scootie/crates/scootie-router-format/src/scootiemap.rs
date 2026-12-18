//! Single-file `.scootiemap` v3 container (`SCMAP03`).
//!
//! Layout (all integers little-endian):
//!
//! ```text
//! 0                  header (variable, unsorted plain binary, ~9.6 KiB)
//! header_len         tiles data: raw MBTiles payloads sorted by (z, x, y)
//! +tiles_len         router data: pack3 chunk payload bytes sorted by id
//! +router_len        geocoder data: zstd CDC chunks (header + SMGC sections)
//! +geocoder_len      metadata bytes
//! +metadata_len      index: zstd-compressed per-component bucket tables
//! ```
//!
//! The header stores per-bucket table offsets/lengths/roots and component roots,
//! so an update client fetches the header, compares bucket roots against its
//! installed index, and then range-fetches only differing bucket tables and
//! payload ranges listed in those tables.
//!
//! Bucket assignment (`BUCKET_COUNT = 64` per component):
//! - tiles: `u64_le(SHA256("SCMAP03TB" || z || x_le || y_le)[..8]) % 64`
//! - router/geocoder chunks: `id % 64`
//!
//! Roots exclude file offsets, so rewriting a file with different offsets keeps
//! content roots stable. Bucket tables are sorted canonical binary stored raw
//! (no compression, so simple C++/embedded parsers need no zstd); decoders also
//! accept zstd-compressed bucket tables when `stored_len != raw_len`.
//!
//! Geocoder storage has two modes. Legacy storage splits an SMGC v1
//! `geocoder.bin` into the 64-byte header and five sections (strings, places,
//! aliases, streets, houses); each part is content-defined chunked with the
//! 16 KiB gear CDC scheme, compressed independently with zstd (level 9), and
//! keyed by a hash of `(section, uncompressed chunk)`. Pack storage writes a
//! prebuilt `SCRGEO1` geocoder pack as one raw `CODEC_RAW` chunk; readers
//! detect the `SCRGEO1\0` payload magic, validate and materialize canonical
//! SMGC v1 for the header length and hash, and expose the pack separately.

use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::geocoder_pack::{materialize_smgc_v1, GEOCODER_PACK_MAGIC};
use crate::tiles::TileKey;
use crate::{sha256, FormatError};

pub const SCOOTIEMAP_MAGIC: &[u8; 8] = b"SCMAP03\0";
pub const SCOOTIEMAP_VERSION: u32 = 3;
pub const SCOOTIEMAP_HEADER_OFFSET: u64 = 0;
pub const BUCKET_COUNT: usize = 64;
pub const COMPONENT_COUNT: usize = 3;
pub const INDEX_FILE_MAGIC: &[u8; 8] = b"SCMIDX03";
pub const INDEX_FILE_VERSION: u32 = 3;

/// Stored chunk is raw bytes.
pub const CODEC_RAW: u8 = 0;
/// Stored chunk is a zstd frame over the raw bytes.
pub const CODEC_ZSTD: u8 = 1;

pub const GEOCODER_HEADER_LEN: usize = 64;
pub const GEOCODER_SECTION_HEADER: u8 = 5;
pub const GEOCODER_SECTION_STRINGS: u8 = 0;
pub const GEOCODER_SECTION_PLACES: u8 = 1;
pub const GEOCODER_SECTION_ALIASES: u8 = 2;
pub const GEOCODER_SECTION_STREETS: u8 = 3;
pub const GEOCODER_SECTION_HOUSES: u8 = 4;
/// Section metadata recorded for a single raw `SCRGEO1` geocoder pack chunk.
pub const GEOCODER_PACK_SECTION: u8 = GEOCODER_SECTION_HEADER;

pub const GEOCODER_CDC_AVG: usize = 16 * 1024;
const GEOCODER_CDC_BITS: u32 = 14;
const GEOCODER_CDC_MIN: usize = GEOCODER_CDC_AVG / 4;
const GEOCODER_CDC_MAX: usize = GEOCODER_CDC_AVG * 4;
const GEAR_SEED: u64 = 0x0053_434F_4F54_4945;

const GEOCODER_ZSTD_LEVEL: i32 = 9;

const HEADER_FIXED_LEN: usize = 344;
const BUCKET_DESCRIPTOR_LEN: usize = 48;
const BUCKET_TABLE_MAGIC: &[u8; 4] = b"SMBT";
const BUCKET_TABLE_VERSION: u8 = 1;
const BUCKET_TABLE_FIXED_LEN: usize = 44;
const TILE_ENTRY_LEN: usize = 1 + 1 + 4 + 4 + 8 + 8 + 32;
const CHUNK_ENTRY_LEN: usize = 1 + 8 + 1 + 4 + 8 + 8 + 4 + 1 + 32;

const MAX_HEADER_LEN: usize = 64 * 1024;
const MAX_REGION_LEN: usize = 16 * 1024;
const MAX_BUCKET_TABLE_RAW: usize = 64 * 1024 * 1024;
const MAX_BUCKET_TABLE_COMPRESSED: usize = 64 * 1024 * 1024;
const MAX_METADATA_LEN: u64 = 64 * 1024 * 1024;
const MAX_TILE_LEN: u64 = 512 * 1024 * 1024;
const MAX_GEOCODER_BIN_LEN: u64 = 2 * 1024 * 1024 * 1024;
// A region's entire SCRGEO1 pack is stored as one raw chunk; the largest
// regions are well over 512 MiB.
const MAX_CHUNK_RAW_LEN: u32 = 2 * 1024 * 1024 * 1024;
const MAX_CHUNK_COMPRESSED_LEN: u64 = 2 * 1024 * 1024 * 1024;

const LEAF_TILE_TAG: &[u8; 8] = b"SCMAP03T";
const LEAF_CHUNK_TAG: &[u8; 8] = b"SCMAP03C";
const BUCKET_ROOT_TAG: &[u8; 8] = b"SCMAP03B";
const COMPONENT_ROOT_TAG: &[u8; 8] = b"SCMAP03R";
const IMAGE_ROOT_TAG: &[u8; 8] = b"SCMAP03I";
const TILE_BUCKET_TAG: &[u8; 8] = b"SCMAP03T";
const GEOCODER_CHUNK_TAG: &[u8; 8] = b"SCMAP03G";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ComponentKind {
    Tiles = 0,
    Router = 1,
    Geocoder = 2,
}

impl ComponentKind {
    pub const ALL: [ComponentKind; COMPONENT_COUNT] = [
        ComponentKind::Tiles,
        ComponentKind::Router,
        ComponentKind::Geocoder,
    ];

    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn from_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(ComponentKind::Tiles),
            1 => Some(ComponentKind::Router),
            2 => Some(ComponentKind::Geocoder),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            ComponentKind::Tiles => "tiles",
            ComponentKind::Router => "router",
            ComponentKind::Geocoder => "geocoder",
        }
    }
}

/// Raw MBTiles tile payload keyed exactly by `(z, x, y)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TileBlob {
    pub key: TileKey,
    pub bytes: Vec<u8>,
}

impl TileBlob {
    pub fn new(key: TileKey, bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            key,
            bytes: bytes.into(),
        }
    }
}

/// One stored component chunk.
///
/// `bytes` is the stored payload (`data_len` bytes in the container), `raw_len`
/// is the uncompressed length, and `sha256` is the SHA-256 of the stored
/// `bytes` (matching pack3's `Pack3Chunk::sha256` and letting update clients
/// verify fetched byte ranges before decoding). `codec` is `CODEC_ZSTD` or
/// `CODEC_RAW`.
///
/// Router chunks: `bytes` are already compressed pack3 chunk bytes,
/// `section` is the pack3 record-kind section (1..=6), and `ordinal` is the
/// chunk order within that section.
///
/// Geocoder chunks: legacy chunks hold zstd-compressed CDC bytes, `section`
/// selects the SMGC header (5) or section (0..=4), and `ordinal` orders chunks
/// inside that section. Pack storage holds one `CODEC_RAW` chunk whose bytes
/// are a complete `SCRGEO1` pack with section 5 and ordinal 0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComponentChunk {
    pub id: u64,
    pub bytes: Vec<u8>,
    pub raw_len: u32,
    pub sha256: [u8; 32],
    pub codec: u8,
    pub section: u8,
    pub ordinal: u32,
}

impl ComponentChunk {
    /// Construct a router chunk in pack3 section 1, ordinal 0.
    /// `sha256` must hash the stored `bytes` (pack3 convention).
    pub fn router(id: u64, bytes: Vec<u8>, raw_len: u32, sha256: [u8; 32]) -> Self {
        Self::router_at(id, bytes, raw_len, sha256, 1, 0)
    }

    /// Construct a router chunk with explicit pack3 section/ordinal.
    pub fn router_at(
        id: u64,
        bytes: Vec<u8>,
        raw_len: u32,
        sha256: [u8; 32],
        section: u8,
        ordinal: u32,
    ) -> Self {
        Self {
            id,
            bytes,
            raw_len,
            sha256,
            codec: CODEC_ZSTD,
            section,
            ordinal,
        }
    }

    /// Convert a `pack3::Pack3Chunk` into a container router chunk, preserving
    /// id, stored bytes, raw_len, stored-bytes sha256, section, and ordinal.
    pub fn from_pack3(chunk: &crate::pack3::Pack3Chunk) -> Self {
        Self {
            id: chunk.id,
            bytes: chunk.bytes.clone(),
            raw_len: chunk.raw_len,
            sha256: chunk.sha256,
            codec: CODEC_ZSTD,
            section: chunk.section,
            ordinal: chunk.ordinal,
        }
    }

    /// Construct a chunk with explicit codec and section/ordinal metadata.
    pub fn new(id: u64, bytes: Vec<u8>, raw_len: u32, sha256: [u8; 32], codec: u8) -> Self {
        Self {
            id,
            bytes,
            raw_len,
            sha256,
            codec,
            section: 0,
            ordinal: 0,
        }
    }
}

/// Inputs for constructing a `.scootiemap` file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImageBuilder {
    pub region: String,
    pub version: String,
    pub tiles: Vec<TileBlob>,
    pub router_chunks: Vec<ComponentChunk>,
    /// Legacy SMGC v1 input; ignored for storage when [`Self::geocoder_pack`] is set.
    pub geocoder_bin: Vec<u8>,
    /// Prebuilt `SCRGEO1` pack written as one raw geocoder chunk.
    pub geocoder_pack: Option<Vec<u8>>,
    pub metadata: Vec<u8>,
}

impl ImageBuilder {
    /// Store a prebuilt `SCRGEO1` pack in the geocoder component.
    pub fn with_geocoder_pack(mut self, pack: Vec<u8>) -> Self {
        self.geocoder_pack = Some(pack);
        self
    }
}

/// Summary of a written or verified `.scootiemap` file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageSummary {
    pub file_len: u64,
    pub file_sha256: [u8; 32],
    /// Image content root (equals `ImageHeader::index_root`).
    pub root: [u8; 32],
    pub header_len: u64,
    pub index_offset: u64,
    pub index_len: u64,
    pub tiles_count: u64,
    pub router_chunks_count: u64,
    pub geocoder_chunks_count: u64,
    pub tile_root: [u8; 32],
    pub router_root: [u8; 32],
    pub geocoder_root: [u8; 32],
}

/// Per-bucket table descriptor stored in the header.
///
/// The writer stores bucket tables uncompressed, so `compressed_len` (the
/// stored payload length) equals `raw_len`. A decoder treats
/// `compressed_len != raw_len` as a zstd-compressed legacy/variant table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BucketDescriptor {
    /// Absolute file offset of the stored table; 0 when the bucket is empty.
    pub offset: u64,
    /// Stored table byte length (`== raw_len` for uncompressed tables).
    pub compressed_len: u32,
    pub raw_len: u32,
    pub root: [u8; 32],
}

impl BucketDescriptor {
    const EMPTY: Self = Self {
        offset: 0,
        compressed_len: 0,
        raw_len: 0,
        root: [0u8; 32],
    };
}

/// Parsed `.scootiemap` header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageHeader {
    pub region: String,
    pub version: String,
    pub file_len: u64,
    pub header_len: u64,
    pub tiles_data_offset: u64,
    pub tiles_data_len: u64,
    pub router_data_offset: u64,
    pub router_data_len: u64,
    pub geocoder_data_offset: u64,
    pub geocoder_data_len: u64,
    pub metadata_offset: u64,
    pub metadata_len: u64,
    pub index_offset: u64,
    pub index_len: u64,
    /// Image content root over component roots, region, version and metadata hash.
    pub index_root: [u8; 32],
    pub tile_root: [u8; 32],
    pub router_root: [u8; 32],
    pub geocoder_root: [u8; 32],
    pub metadata_sha256: [u8; 32],
    pub geocoder_bin_len: u64,
    pub geocoder_bin_sha256: [u8; 32],
    pub tiles_count: u64,
    pub router_chunks_count: u64,
    pub geocoder_chunks_count: u64,
    pub buckets: [[BucketDescriptor; BUCKET_COUNT]; COMPONENT_COUNT],
}

impl ImageHeader {
    pub fn bucket_descriptor(
        &self,
        component: ComponentKind,
        bucket: usize,
    ) -> Option<&BucketDescriptor> {
        self.buckets.get(component.index())?.get(bucket)
    }

    pub fn bucket_root(&self, component: ComponentKind, bucket: usize) -> Option<[u8; 32]> {
        self.bucket_descriptor(component, bucket)
            .map(|desc| desc.root)
    }

    pub fn header_range(&self) -> (u64, u64) {
        (SCOOTIEMAP_HEADER_OFFSET, self.header_len)
    }

    pub fn tiles_range(&self) -> (u64, u64) {
        (self.tiles_data_offset, self.tiles_data_len)
    }

    pub fn router_range(&self) -> (u64, u64) {
        (self.router_data_offset, self.router_data_len)
    }

    pub fn geocoder_range(&self) -> (u64, u64) {
        (self.geocoder_data_offset, self.geocoder_data_len)
    }

    pub fn metadata_range(&self) -> (u64, u64) {
        (self.metadata_offset, self.metadata_len)
    }

    pub fn index_range(&self) -> (u64, u64) {
        (self.index_offset, self.index_len)
    }

    pub fn component_data_range(&self, component: ComponentKind) -> (u64, u64) {
        match component {
            ComponentKind::Tiles => self.tiles_range(),
            ComponentKind::Router => self.router_range(),
            ComponentKind::Geocoder => self.geocoder_range(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexEntry {
    Tile {
        key: TileKey,
        data_offset: u64,
        data_len: u64,
        sha256: [u8; 32],
    },
    Chunk {
        id: u64,
        section: u8,
        ordinal: u32,
        data_offset: u64,
        data_len: u64,
        raw_len: u32,
        codec: u8,
        sha256: [u8; 32],
    },
}

impl IndexEntry {
    /// Build a [`ComponentChunk`] from a chunk index entry and its fetched
    /// stored bytes (for example from a target range response).
    pub fn to_chunk(&self, bytes: Vec<u8>) -> Result<ComponentChunk, FormatError> {
        match self {
            IndexEntry::Chunk {
                id,
                section,
                ordinal,
                data_len,
                raw_len,
                codec,
                sha256,
                ..
            } => {
                if bytes.len() as u64 != *data_len {
                    return Err(FormatError::new(
                        "fetched chunk bytes do not match index data_len",
                    ));
                }
                Ok(ComponentChunk {
                    id: *id,
                    bytes,
                    raw_len: *raw_len,
                    sha256: *sha256,
                    codec: *codec,
                    section: *section,
                    ordinal: *ordinal,
                })
            }
            IndexEntry::Tile { .. } => Err(FormatError::new(
                "tile index entry is not a component chunk",
            )),
        }
    }

    pub fn data_offset(&self) -> u64 {
        match self {
            IndexEntry::Tile { data_offset, .. } | IndexEntry::Chunk { data_offset, .. } => {
                *data_offset
            }
        }
    }

    pub fn data_len(&self) -> u64 {
        match self {
            IndexEntry::Tile { data_len, .. } | IndexEntry::Chunk { data_len, .. } => *data_len,
        }
    }

    pub fn sha256(&self) -> [u8; 32] {
        match self {
            IndexEntry::Tile { sha256, .. } | IndexEntry::Chunk { sha256, .. } => *sha256,
        }
    }
}

/// One component bucket leaf table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BucketTable {
    pub component: ComponentKind,
    pub bucket: usize,
    pub root: [u8; 32],
    pub entries: Vec<IndexEntry>,
}

/// Full installed/target content index: header plus all bucket leaf tables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageIndex {
    pub header: ImageHeader,
    pub buckets: [Vec<BucketTable>; COMPONENT_COUNT],
}

impl ImageIndex {
    pub fn bucket(&self, component: ComponentKind, bucket: usize) -> &BucketTable {
        &self.buckets[component.index()][bucket]
    }

    pub fn bucket_root(&self, component: ComponentKind, bucket: usize) -> [u8; 32] {
        self.buckets[component.index()][bucket].root
    }
}

/// Fully decoded `.scootiemap` contents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedImage {
    pub region: String,
    pub version: String,
    pub tiles: Vec<TileBlob>,
    pub router_chunks: Vec<ComponentChunk>,
    /// Canonical SMGC v1 bytes materialized from the pack (or legacy chunks).
    pub geocoder_bin: Vec<u8>,
    /// Exact `SCRGEO1` pack when the container stores a raw pack chunk.
    pub geocoder_pack: Option<Vec<u8>>,
    pub metadata: Vec<u8>,
    pub summary: ImageSummary,
}

// ---------------------------------------------------------------------------
// Small binary helpers

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn push_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn read_u32_at(data: &[u8], offset: usize) -> Result<u32, FormatError> {
    let bytes: [u8; 4] = data
        .get(offset..offset + 4)
        .ok_or_else(|| FormatError::new("truncated u32"))?
        .try_into()
        .unwrap();
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64_at(data: &[u8], offset: usize) -> Result<u64, FormatError> {
    let bytes: [u8; 8] = data
        .get(offset..offset + 8)
        .ok_or_else(|| FormatError::new("truncated u64"))?
        .try_into()
        .unwrap();
    Ok(u64::from_le_bytes(bytes))
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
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
            .ok_or_else(|| FormatError::new("offset overflow"))?;
        if end > self.data.len() {
            return Err(FormatError::new("unexpected end of data"));
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, FormatError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, FormatError> {
        let bytes: [u8; 4] = self.take(4)?.try_into().unwrap();
        Ok(u32::from_le_bytes(bytes))
    }

    fn u64(&mut self) -> Result<u64, FormatError> {
        let bytes: [u8; 8] = self.take(8)?.try_into().unwrap();
        Ok(u64::from_le_bytes(bytes))
    }

    fn hash(&mut self) -> Result<[u8; 32], FormatError> {
        Ok(self.take(32)?.try_into().unwrap())
    }

    fn finish(&self) -> Result<(), FormatError> {
        if self.pos == self.data.len() {
            Ok(())
        } else {
            Err(FormatError::new("trailing bytes after parsed structure"))
        }
    }
}

fn checked_range_end(offset: u64, len: u64, what: &str) -> Result<u64, FormatError> {
    offset
        .checked_add(len)
        .ok_or_else(|| FormatError::new(format!("{what} range overflow")))
}

// ---------------------------------------------------------------------------
// zstd helpers and CRC32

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
    expected_len: usize,
    limit: usize,
    label: &str,
) -> Result<Vec<u8>, FormatError> {
    if expected_len > limit {
        return Err(FormatError::new(format!(
            "{label} raw length {expected_len} exceeds limit {limit}"
        )));
    }
    if compressed.is_empty() {
        return Err(FormatError::new(format!(
            "{label} compressed payload is empty"
        )));
    }
    let decoder = zstd::stream::read::Decoder::new(compressed)
        .map_err(|e| FormatError::new(format!("{label} zstd init: {e}")))?;
    let mut out = Vec::with_capacity(expected_len);
    let mut limited = decoder.take(expected_len as u64 + 1);
    limited
        .read_to_end(&mut out)
        .map_err(|e| FormatError::new(format!("{label} zstd decompress: {e}")))?;
    if out.len() != expected_len {
        return Err(FormatError::new(format!(
            "{label} decompressed length {} does not match expected {expected_len}",
            out.len()
        )));
    }
    Ok(out)
}

const fn make_crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if crc & 1 != 0 {
                crc = 0xEDB8_8320 ^ (crc >> 1);
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

static CRC32_TABLE: [u32; 256] = make_crc32_table();

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        let idx = ((crc ^ byte as u32) & 0xFF) as usize;
        crc = CRC32_TABLE[idx] ^ (crc >> 8);
    }
    !crc
}

// ---------------------------------------------------------------------------
// Geocoder SMGC parsing and gear CDC

struct SmgcSections {
    /// Ranges indexed by section code: 0 strings, 1 places, 2 aliases, 3
    /// streets, 4 houses, 5 header.
    ranges: [(usize, usize); 6],
}

fn parse_smgc_sections(data: &[u8]) -> Result<SmgcSections, FormatError> {
    if data.is_empty() {
        return Err(FormatError::new("empty geocoder.bin"));
    }
    if data.len() < GEOCODER_HEADER_LEN {
        return Err(FormatError::new("geocoder.bin header truncated"));
    }
    if data.len() > u32::MAX as usize {
        return Err(FormatError::new("geocoder.bin exceeds SMGC u32 offsets"));
    }
    if &data[0..4] != b"SMGC" {
        return Err(FormatError::new("geocoder.bin bad magic"));
    }
    let version = read_u32_at(data, 4)?;
    if version != 1 {
        return Err(FormatError::new(format!(
            "geocoder.bin unsupported version {version}"
        )));
    }
    let flags = read_u32_at(data, 8)?;
    if flags != 0 {
        return Err(FormatError::new("geocoder.bin unsupported flags"));
    }
    let expected_crc = read_u32_at(data, 12)?;
    let actual_crc = crc32_ieee(&data[GEOCODER_HEADER_LEN..]);
    if actual_crc != expected_crc {
        return Err(FormatError::new(format!(
            "geocoder.bin CRC32 mismatch (header {expected_crc:08x}, actual {actual_crc:08x})"
        )));
    }

    let place_count = read_u32_at(data, 16)? as usize;
    let alias_count = read_u32_at(data, 20)? as usize;
    let street_count = read_u32_at(data, 24)? as usize;
    let _address_count = read_u32_at(data, 28)?;
    let strings_off = read_u32_at(data, 32)? as usize;
    let strings_len = read_u32_at(data, 36)? as usize;
    let places_off = read_u32_at(data, 40)? as usize;
    let aliases_off = read_u32_at(data, 44)? as usize;
    let streets_off = read_u32_at(data, 48)? as usize;
    let houses_off = read_u32_at(data, 52)? as usize;
    let houses_len = read_u32_at(data, 56)? as usize;
    let _reserved = read_u32_at(data, 60)?;

    if strings_off != GEOCODER_HEADER_LEN {
        return Err(FormatError::new(
            "geocoder.bin strings section must start at byte 64",
        ));
    }
    let place_bytes = place_count
        .checked_mul(32)
        .ok_or_else(|| FormatError::new("geocoder.bin place count overflow"))?;
    let alias_bytes = alias_count
        .checked_mul(16)
        .ok_or_else(|| FormatError::new("geocoder.bin alias count overflow"))?;
    let street_bytes = street_count
        .checked_mul(36)
        .ok_or_else(|| FormatError::new("geocoder.bin street count overflow"))?;

    let strings_end = strings_off
        .checked_add(strings_len)
        .ok_or_else(|| FormatError::new("geocoder.bin strings range overflow"))?;
    if places_off < strings_end || places_off - strings_end > 3 {
        return Err(FormatError::new(
            "geocoder.bin strings/places section offsets inconsistent",
        ));
    }
    let places_end = places_off
        .checked_add(place_bytes)
        .ok_or_else(|| FormatError::new("geocoder.bin places range overflow"))?;
    if places_end != aliases_off {
        return Err(FormatError::new(
            "geocoder.bin places/aliases sections are not contiguous",
        ));
    }
    let aliases_end = aliases_off
        .checked_add(alias_bytes)
        .ok_or_else(|| FormatError::new("geocoder.bin aliases range overflow"))?;
    if aliases_end != streets_off {
        return Err(FormatError::new(
            "geocoder.bin aliases/streets sections are not contiguous",
        ));
    }
    let streets_end = streets_off
        .checked_add(street_bytes)
        .ok_or_else(|| FormatError::new("geocoder.bin streets range overflow"))?;
    if streets_end != houses_off {
        return Err(FormatError::new(
            "geocoder.bin streets/houses sections are not contiguous",
        ));
    }
    let houses_end = houses_off
        .checked_add(houses_len)
        .ok_or_else(|| FormatError::new("geocoder.bin houses range overflow"))?;
    if houses_end != data.len() {
        return Err(FormatError::new(
            "geocoder.bin houses section does not end at EOF",
        ));
    }

    let ranges = [
        (strings_off, places_off),
        (places_off, aliases_off),
        (aliases_off, streets_off),
        (streets_off, houses_off),
        (houses_off, houses_end),
        (0, GEOCODER_HEADER_LEN),
    ];
    Ok(SmgcSections { ranges })
}

const fn make_gear_table() -> [u16; 256] {
    let mut table = [0u16; 256];
    let mut x = GEAR_SEED;
    let mut i = 0usize;
    while i < 256 {
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        table[i] = (z & 0xFFFF) as u16;
        i += 1;
    }
    table
}

static GEAR_TABLE: [u16; 256] = make_gear_table();

/// Content-defined chunk intervals matching the mapdiff gear CDC (16 KiB avg).
fn cdc_chunk_ranges(data: &[u8]) -> Vec<(usize, usize)> {
    if data.is_empty() {
        return Vec::new();
    }
    let mask = ((1u32 << GEOCODER_CDC_BITS) - 1) as u16;
    let mut boundaries: Vec<usize> = Vec::new();
    let mut h: u16 = 0;
    for (pos, &byte) in data.iter().enumerate() {
        h = (h << 1).wrapping_add(GEAR_TABLE[byte as usize]);
        if h & mask == 0 {
            boundaries.push(pos + 1);
        }
    }

    let total_len = data.len();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut idx = 0usize;
    while start < total_len {
        let min_end = start + GEOCODER_CDC_MIN;
        let max_end = (start + GEOCODER_CDC_MAX).min(total_len);
        while idx < boundaries.len() && boundaries[idx] < min_end {
            idx += 1;
        }
        let mut end;
        if idx < boundaries.len() && boundaries[idx] <= max_end {
            end = boundaries[idx];
            idx += 1;
        } else {
            end = max_end;
        }
        if end > total_len {
            end = total_len;
        }
        if end <= start {
            end = (start + GEOCODER_CDC_MIN).min(total_len);
        }
        out.push((start, end));
        start = end;
    }
    out
}

fn geocoder_chunk_id(section: u8, chunk_sha: &[u8; 32]) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(GEOCODER_CHUNK_TAG);
    hasher.update([section]);
    hasher.update(chunk_sha);
    let digest: [u8; 32] = hasher.finalize().into();
    let id = u64::from_le_bytes(digest[..8].try_into().unwrap());
    if id == 0 {
        1
    } else {
        id
    }
}

/// Split an SMGC v1 `geocoder.bin` into zstd-compressed CDC chunks.
///
/// Empty input produces no chunks. Non-empty input must be a valid SMGC v1
/// header + contiguous payload sections; CRC32 is verified.
pub fn encode_geocoder_chunks(geocoder_bin: &[u8]) -> Result<Vec<ComponentChunk>, FormatError> {
    if geocoder_bin.is_empty() {
        return Ok(Vec::new());
    }
    let layout = parse_smgc_sections(geocoder_bin)?;
    let mut out = Vec::new();
    let mut seen_ids: Vec<(u64, [u8; 32])> = Vec::new();
    for &section in &[
        GEOCODER_SECTION_HEADER,
        GEOCODER_SECTION_STRINGS,
        GEOCODER_SECTION_PLACES,
        GEOCODER_SECTION_ALIASES,
        GEOCODER_SECTION_STREETS,
        GEOCODER_SECTION_HOUSES,
    ] {
        let (start, end) = layout.ranges[section as usize];
        let section_bytes = &geocoder_bin[start..end];
        let ranges = cdc_chunk_ranges(section_bytes);
        for (ordinal, (chunk_start, chunk_end)) in ranges.into_iter().enumerate() {
            let raw = &section_bytes[chunk_start..chunk_end];
            let raw_len = u32::try_from(raw.len())
                .map_err(|_| FormatError::new("geocoder chunk too large"))?;
            let raw_sha = sha256(raw);
            let id = geocoder_chunk_id(section, &raw_sha);
            if let Some((_, prev_sha)) = seen_ids.iter().find(|(prev_id, _)| *prev_id == id) {
                if prev_sha != &raw_sha {
                    return Err(FormatError::new("geocoder chunk id collision"));
                }
            } else {
                seen_ids.push((id, raw_sha));
            }
            let compressed = zstd_compress(raw, GEOCODER_ZSTD_LEVEL)?;
            let stored_sha = sha256(&compressed);
            out.push(ComponentChunk {
                id,
                bytes: compressed,
                raw_len,
                sha256: stored_sha,
                codec: CODEC_ZSTD,
                section,
                ordinal: u32::try_from(ordinal)
                    .map_err(|_| FormatError::new("geocoder chunk ordinal overflow"))?,
            });
        }
    }
    Ok(out)
}

fn geocoder_pack_chunk(pack: &[u8]) -> Result<(ComponentChunk, Vec<u8>), FormatError> {
    if pack.is_empty() {
        return Err(FormatError::new("empty geocoder pack"));
    }
    if pack.len() > MAX_CHUNK_RAW_LEN as usize {
        return Err(FormatError::new(
            "geocoder pack exceeds chunk raw size limit",
        ));
    }
    let raw_len = u32::try_from(pack.len())
        .map_err(|_| FormatError::new("geocoder pack exceeds u32 length"))?;
    let canonical = materialize_smgc_v1(pack)?;
    let digest = sha256(pack);
    let id = geocoder_chunk_id(GEOCODER_PACK_SECTION, &digest);
    let chunk = ComponentChunk {
        id,
        bytes: pack.to_vec(),
        raw_len,
        sha256: digest,
        codec: CODEC_RAW,
        section: GEOCODER_PACK_SECTION,
        ordinal: 0,
    };
    Ok((chunk, canonical))
}

fn decode_chunk_payload(chunk: &ComponentChunk) -> Result<Vec<u8>, FormatError> {
    if chunk.raw_len > MAX_CHUNK_RAW_LEN {
        return Err(FormatError::new(format!(
            "chunk raw_len {} exceeds limit",
            chunk.raw_len
        )));
    }
    let actual = sha256(&chunk.bytes);
    if actual != chunk.sha256 {
        return Err(FormatError::new("chunk stored SHA-256 mismatch"));
    }
    match chunk.codec {
        CODEC_RAW => {
            if chunk.bytes.len() != chunk.raw_len as usize {
                return Err(FormatError::new("raw chunk length does not match raw_len"));
            }
            Ok(chunk.bytes.clone())
        }
        CODEC_ZSTD => zstd_decompress_exact(
            &chunk.bytes,
            chunk.raw_len as usize,
            MAX_CHUNK_RAW_LEN as usize,
            "chunk",
        ),
        other => Err(FormatError::new(format!("unsupported chunk codec {other}"))),
    }
}

/// Decode one component chunk's uncompressed bytes after verifying its stored
/// hash and length.
pub fn decode_component_chunk_raw(chunk: &ComponentChunk) -> Result<Vec<u8>, FormatError> {
    decode_chunk_payload(chunk)
}

/// Alias for [`encode_geocoder_chunks`].
pub fn geocoder_chunks_from_bytes(geocoder_bin: &[u8]) -> Result<Vec<ComponentChunk>, FormatError> {
    encode_geocoder_chunks(geocoder_bin)
}

/// Reconstruct exact SMGC v1 `geocoder.bin` bytes from chunks.
pub fn decode_geocoder_chunks(chunks: &[ComponentChunk]) -> Result<Vec<u8>, FormatError> {
    if chunks.is_empty() {
        return Ok(Vec::new());
    }
    let mut by_section: [Vec<&ComponentChunk>; 6] = std::array::from_fn(|_| Vec::new());
    for chunk in chunks {
        let section = chunk.section as usize;
        if section >= by_section.len() {
            return Err(FormatError::new(format!(
                "invalid geocoder chunk section {}",
                chunk.section
            )));
        }
        by_section[section].push(chunk);
    }
    if by_section[GEOCODER_SECTION_HEADER as usize].len() != 1 {
        return Err(FormatError::new(
            "geocoder chunks must contain exactly one header chunk",
        ));
    }

    let mut out = Vec::new();
    for &section in &[
        GEOCODER_SECTION_HEADER,
        GEOCODER_SECTION_STRINGS,
        GEOCODER_SECTION_PLACES,
        GEOCODER_SECTION_ALIASES,
        GEOCODER_SECTION_STREETS,
        GEOCODER_SECTION_HOUSES,
    ] {
        let mut list = by_section[section as usize].clone();
        list.sort_by_key(|chunk| chunk.ordinal);
        for (expected_ordinal, chunk) in list.iter().enumerate() {
            if chunk.ordinal != expected_ordinal as u32 {
                return Err(FormatError::new(format!(
                    "geocoder section {section} chunk ordinals not contiguous at {expected_ordinal}"
                )));
            }
            let raw = decode_chunk_payload(chunk)?;
            if section == GEOCODER_SECTION_HEADER && raw.len() != GEOCODER_HEADER_LEN {
                return Err(FormatError::new("geocoder header chunk has wrong length"));
            }
            out.extend_from_slice(&raw);
        }
    }
    parse_smgc_sections(&out)?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// Roots and bucket assignment

/// Bucket assignment for a tile key.
pub fn tile_bucket(key: TileKey) -> usize {
    bucket_of_tile(key)
}

/// Bucket assignment for a router/geocoder chunk id.
pub fn chunk_bucket(id: u64) -> usize {
    bucket_of_chunk(id)
}

fn bucket_of_tile(key: TileKey) -> usize {
    let mut hasher = Sha256::new();
    hasher.update(TILE_BUCKET_TAG);
    hasher.update([key.z]);
    hasher.update(key.x.to_le_bytes());
    hasher.update(key.y.to_le_bytes());
    let digest: [u8; 32] = hasher.finalize().into();
    let value = u64::from_le_bytes(digest[..8].try_into().unwrap());
    (value % BUCKET_COUNT as u64) as usize
}

fn bucket_of_chunk(id: u64) -> usize {
    (id % BUCKET_COUNT as u64) as usize
}

fn tile_leaf_hash(key: TileKey, digest: &[u8; 32]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(LEAF_TILE_TAG);
    hasher.update([key.z]);
    hasher.update(key.x.to_le_bytes());
    hasher.update(key.y.to_le_bytes());
    hasher.update(digest);
    hasher.finalize().into()
}

#[allow(clippy::too_many_arguments)]
fn chunk_leaf_hash(
    id: u64,
    section: u8,
    ordinal: u32,
    raw_len: u32,
    codec: u8,
    digest: &[u8; 32],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(LEAF_CHUNK_TAG);
    hasher.update(id.to_le_bytes());
    hasher.update([section]);
    hasher.update(ordinal.to_le_bytes());
    hasher.update(raw_len.to_le_bytes());
    hasher.update([codec]);
    hasher.update(digest);
    hasher.finalize().into()
}

fn entry_leaf_hash(entry: &IndexEntry) -> [u8; 32] {
    match entry {
        IndexEntry::Tile { key, sha256, .. } => tile_leaf_hash(*key, sha256),
        IndexEntry::Chunk {
            id,
            section,
            ordinal,
            raw_len,
            codec,
            sha256,
            ..
        } => chunk_leaf_hash(*id, *section, *ordinal, *raw_len, *codec, sha256),
    }
}

fn compute_bucket_root(
    component: ComponentKind,
    bucket: usize,
    entries: &[IndexEntry],
) -> Result<[u8; 32], FormatError> {
    let mut hasher = Sha256::new();
    hasher.update(BUCKET_ROOT_TAG);
    hasher.update([component.index() as u8]);
    hasher.update([bucket as u8]);
    hasher.update((entries.len() as u64).to_le_bytes());
    for entry in entries {
        hasher.update(entry_leaf_hash(entry));
    }
    Ok(hasher.finalize().into())
}

fn compute_component_root(
    component: ComponentKind,
    bucket_roots: &[[u8; 32]; BUCKET_COUNT],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(COMPONENT_ROOT_TAG);
    hasher.update([component.index() as u8]);
    for root in bucket_roots {
        hasher.update(root);
    }
    hasher.finalize().into()
}

fn compute_image_root(
    tile_root: &[u8; 32],
    router_root: &[u8; 32],
    geocoder_root: &[u8; 32],
    metadata_sha256: &[u8; 32],
    region: &str,
    version: &str,
) -> Result<[u8; 32], FormatError> {
    let region_len =
        u32::try_from(region.len()).map_err(|_| FormatError::new("region string too long"))?;
    let version_len =
        u32::try_from(version.len()).map_err(|_| FormatError::new("version string too long"))?;
    let mut hasher = Sha256::new();
    hasher.update(IMAGE_ROOT_TAG);
    hasher.update(tile_root);
    hasher.update(router_root);
    hasher.update(geocoder_root);
    hasher.update(metadata_sha256);
    hasher.update(region_len.to_le_bytes());
    hasher.update(region.as_bytes());
    hasher.update(version_len.to_le_bytes());
    hasher.update(version.as_bytes());
    Ok(hasher.finalize().into())
}

/// Recompute the SCMAP03 component root over sorted 64-bit chunk entries.
/// Matches the root written by [`write_scootiemap`] for router/geocoder chunks.
pub fn compute_chunk_component_root(
    component: ComponentKind,
    chunks: &[ComponentChunk],
) -> Result<[u8; 32], FormatError> {
    let metas: Vec<ChunkMeta> = chunks
        .iter()
        .map(|chunk| {
            (
                chunk.id,
                chunk.bytes.len() as u64,
                chunk.raw_len,
                chunk.codec,
                chunk.section,
                chunk.ordinal,
                chunk.sha256,
            )
        })
        .collect();
    compute_chunk_component_root_meta(component, &metas)
}

/// Compute a chunk component root from chunk metadata without stored bytes.
#[allow(clippy::too_many_arguments)]
pub fn compute_chunk_component_root_single(
    component: ComponentKind,
    id: u64,
    data_len: u64,
    raw_len: u32,
    codec: u8,
    section: u8,
    ordinal: u32,
    sha256: [u8; 32],
) -> Result<[u8; 32], FormatError> {
    compute_chunk_component_root_meta(
        component,
        &[(id, data_len, raw_len, codec, section, ordinal, sha256)],
    )
}

type ChunkMeta = (u64, u64, u32, u8, u8, u32, [u8; 32]);

fn compute_chunk_component_root_meta(
    component: ComponentKind,
    chunks: &[ChunkMeta],
) -> Result<[u8; 32], FormatError> {
    if component == ComponentKind::Tiles {
        return Err(FormatError::new(
            "chunk component root requires router/geocoder",
        ));
    }
    let mut per_bucket: Vec<Vec<IndexEntry>> = (0..BUCKET_COUNT).map(|_| Vec::new()).collect();
    let mut seen_ids = std::collections::HashSet::new();
    for &(id, data_len, raw_len, codec, section, ordinal, sha256) in chunks {
        if !seen_ids.insert(id) {
            return Err(FormatError::new("duplicate chunk id"));
        }
        if component == ComponentKind::Router && !matches!(section, 1..=6) {
            return Err(FormatError::new("router chunk section must be 1..=6"));
        }
        if component == ComponentKind::Geocoder && section > GEOCODER_SECTION_HEADER {
            return Err(FormatError::new("geocoder chunk section out of range"));
        }
        if codec != CODEC_RAW && codec != CODEC_ZSTD {
            return Err(FormatError::new("chunk codec unsupported"));
        }
        let bucket = bucket_of_chunk(id);
        per_bucket[bucket].push(IndexEntry::Chunk {
            id,
            section,
            ordinal,
            data_offset: 0,
            data_len,
            raw_len,
            codec,
            sha256,
        });
    }
    let mut roots = [[0u8; 32]; BUCKET_COUNT];
    for (bucket, entries) in per_bucket.iter_mut().enumerate() {
        entries.sort_by_key(|entry| match entry {
            IndexEntry::Chunk {
                id,
                section,
                ordinal,
                ..
            } => (*id, *section, *ordinal),
            IndexEntry::Tile { .. } => unreachable!(),
        });
        roots[bucket] = compute_bucket_root(component, bucket, entries)?;
    }
    Ok(compute_component_root(component, &roots))
}

/// Recompute the SCMAP03 tile component root from sorted tile content hashes.
pub fn compute_tile_component_root(tiles: &[(TileKey, [u8; 32])]) -> Result<[u8; 32], FormatError> {
    let mut per_bucket: Vec<Vec<IndexEntry>> = (0..BUCKET_COUNT).map(|_| Vec::new()).collect();
    let mut sorted: Vec<(TileKey, [u8; 32])> = tiles.to_vec();
    sorted.sort_by_key(|(key, _)| *key);
    for pair in sorted.windows(2) {
        if pair[0].0 == pair[1].0 {
            return Err(FormatError::new("duplicate tile key"));
        }
    }
    for (key, digest) in sorted {
        let bucket = bucket_of_tile(key);
        per_bucket[bucket].push(IndexEntry::Tile {
            key,
            data_offset: 0,
            data_len: 0,
            sha256: digest,
        });
    }
    let mut roots = [[0u8; 32]; BUCKET_COUNT];
    for (bucket, entries) in per_bucket.iter().enumerate() {
        roots[bucket] = compute_bucket_root(ComponentKind::Tiles, bucket, entries)?;
    }
    Ok(compute_component_root(ComponentKind::Tiles, &roots))
}

/// Recompute the SCMAP03 image root over component roots and metadata hash.
pub fn compute_image_root_from_parts(
    tile_root: &[u8; 32],
    router_root: &[u8; 32],
    geocoder_root: &[u8; 32],
    metadata_sha256: &[u8; 32],
    region: &str,
    version: &str,
) -> Result<[u8; 32], FormatError> {
    compute_image_root(
        tile_root,
        router_root,
        geocoder_root,
        metadata_sha256,
        region,
        version,
    )
}

// ---------------------------------------------------------------------------
// Header serialization and parsing

fn expected_header_len(region_len: usize, version_len: usize) -> Result<usize, FormatError> {
    if region_len > MAX_REGION_LEN || version_len > MAX_REGION_LEN {
        return Err(FormatError::new("region/version string too long"));
    }
    let len = HEADER_FIXED_LEN
        .checked_add(region_len)
        .and_then(|v| v.checked_add(version_len))
        .and_then(|v| v.checked_add(COMPONENT_COUNT * BUCKET_COUNT * BUCKET_DESCRIPTOR_LEN))
        .ok_or_else(|| FormatError::new("header length overflow"))?;
    if len > MAX_HEADER_LEN {
        return Err(FormatError::new(format!(
            "header length {len} exceeds limit {MAX_HEADER_LEN}"
        )));
    }
    Ok(len)
}

fn serialize_header(header: &ImageHeader) -> Result<Vec<u8>, FormatError> {
    let expected = expected_header_len(header.region.len(), header.version.len())?;
    if header.header_len != expected as u64 {
        return Err(FormatError::new(format!(
            "header_len {} does not match encoded length {expected}",
            header.header_len
        )));
    }
    let region_len = u32::try_from(header.region.len())
        .map_err(|_| FormatError::new("region string too long"))?;
    let version_len = u32::try_from(header.version.len())
        .map_err(|_| FormatError::new("version string too long"))?;
    let mut out = Vec::with_capacity(expected);
    out.extend_from_slice(SCOOTIEMAP_MAGIC);
    push_u32(&mut out, SCOOTIEMAP_VERSION);
    push_u32(&mut out, 0);
    push_u64(&mut out, header.file_len);
    push_u64(&mut out, header.header_len);
    push_u64(&mut out, header.tiles_data_offset);
    push_u64(&mut out, header.tiles_data_len);
    push_u64(&mut out, header.router_data_offset);
    push_u64(&mut out, header.router_data_len);
    push_u64(&mut out, header.geocoder_data_offset);
    push_u64(&mut out, header.geocoder_data_len);
    push_u64(&mut out, header.metadata_offset);
    push_u64(&mut out, header.metadata_len);
    push_u64(&mut out, header.index_offset);
    push_u64(&mut out, header.index_len);
    out.extend_from_slice(&header.index_root);
    out.extend_from_slice(&header.tile_root);
    out.extend_from_slice(&header.router_root);
    out.extend_from_slice(&header.geocoder_root);
    out.extend_from_slice(&header.metadata_sha256);
    push_u64(&mut out, header.geocoder_bin_len);
    out.extend_from_slice(&header.geocoder_bin_sha256);
    push_u64(&mut out, header.tiles_count);
    push_u64(&mut out, header.router_chunks_count);
    push_u64(&mut out, header.geocoder_chunks_count);
    push_u32(&mut out, region_len);
    push_u32(&mut out, version_len);
    out.extend_from_slice(header.region.as_bytes());
    out.extend_from_slice(header.version.as_bytes());
    for buckets in header.buckets.iter().take(COMPONENT_COUNT) {
        for desc in buckets.iter().take(BUCKET_COUNT) {
            push_u64(&mut out, desc.offset);
            push_u32(&mut out, desc.compressed_len);
            push_u32(&mut out, desc.raw_len);
            out.extend_from_slice(&desc.root);
        }
    }
    if out.len() != expected {
        return Err(FormatError::new("internal header length mismatch"));
    }
    Ok(out)
}

fn validate_header_structure(header: &ImageHeader) -> Result<(), FormatError> {
    let expected = expected_header_len(header.region.len(), header.version.len())?;
    if header.header_len != expected as u64 {
        return Err(FormatError::new("header_len mismatch"));
    }
    if header.file_len < header.header_len {
        return Err(FormatError::new("file_len smaller than header_len"));
    }
    if header.metadata_len > MAX_METADATA_LEN {
        return Err(FormatError::new("metadata section exceeds limit"));
    }
    if header.geocoder_bin_len > MAX_GEOCODER_BIN_LEN {
        return Err(FormatError::new("geocoder_bin_len exceeds limit"));
    }

    let named_sections = [
        ("tiles", header.tiles_data_offset, header.tiles_data_len),
        ("router", header.router_data_offset, header.router_data_len),
        (
            "geocoder",
            header.geocoder_data_offset,
            header.geocoder_data_len,
        ),
        ("metadata", header.metadata_offset, header.metadata_len),
        ("index", header.index_offset, header.index_len),
    ];
    let mut ranges: Vec<(&str, u64, u64)> = Vec::new();
    for (name, offset, len) in named_sections {
        let end = checked_range_end(offset, len, name)?;
        if end > header.file_len {
            return Err(FormatError::new(format!(
                "{name} section extends past file_len"
            )));
        }
        if len > 0 {
            if offset < header.header_len {
                return Err(FormatError::new(format!("{name} section overlaps header")));
            }
            ranges.push((name, offset, end));
        }
    }
    for i in 0..ranges.len() {
        for j in (i + 1)..ranges.len() {
            let (a_name, a_start, a_end) = ranges[i];
            let (b_name, b_start, b_end) = ranges[j];
            if a_start < b_end && b_start < a_end {
                return Err(FormatError::new(format!(
                    "{a_name} and {b_name} sections overlap"
                )));
            }
        }
    }

    if header.geocoder_bin_len == 0 && header.geocoder_chunks_count != 0 {
        return Err(FormatError::new(
            "geocoder_bin_len is zero but geocoder chunks are present",
        ));
    }

    let index_end = checked_range_end(header.index_offset, header.index_len, "index")?;
    let mut table_ranges: Vec<(usize, usize, u64, u64)> = Vec::new();
    for component in 0..COMPONENT_COUNT {
        let kind = ComponentKind::from_index(component).unwrap();
        for bucket in 0..BUCKET_COUNT {
            let desc = &header.buckets[component][bucket];
            if desc.compressed_len == 0 {
                if desc.offset != 0 || desc.raw_len != 0 {
                    return Err(FormatError::new(format!(
                        "empty {} bucket {bucket} has non-zero offset/raw_len",
                        kind.name()
                    )));
                }
                let empty_root = compute_bucket_root(kind, bucket, &[])?;
                if desc.root != empty_root {
                    return Err(FormatError::new(format!(
                        "empty {} bucket {bucket} root mismatch",
                        kind.name()
                    )));
                }
            } else {
                if desc.raw_len == 0
                    || desc.raw_len as usize > MAX_BUCKET_TABLE_RAW
                    || desc.compressed_len as usize > MAX_BUCKET_TABLE_COMPRESSED
                {
                    return Err(FormatError::new(format!(
                        "{} bucket {bucket} table size out of bounds",
                        kind.name()
                    )));
                }
                let end = desc
                    .offset
                    .checked_add(desc.compressed_len as u64)
                    .ok_or_else(|| FormatError::new("bucket table range overflow"))?;
                if desc.offset < header.index_offset || end > index_end {
                    return Err(FormatError::new(format!(
                        "{} bucket {bucket} table outside index section",
                        kind.name()
                    )));
                }
                table_ranges.push((component, bucket, desc.offset, end));
            }
        }
    }
    for i in 0..table_ranges.len() {
        for j in (i + 1)..table_ranges.len() {
            let (_, _, a_start, a_end) = table_ranges[i];
            let (_, _, b_start, b_end) = table_ranges[j];
            if a_start < b_end && b_start < a_end {
                return Err(FormatError::new("bucket table ranges overlap"));
            }
        }
    }

    let mut roots: [[[u8; 32]; BUCKET_COUNT]; COMPONENT_COUNT] =
        [[[0u8; 32]; BUCKET_COUNT]; COMPONENT_COUNT];
    for (component, component_roots) in roots.iter_mut().enumerate() {
        for (bucket, root) in component_roots.iter_mut().enumerate() {
            *root = header.buckets[component][bucket].root;
        }
    }
    let tile_root = compute_component_root(ComponentKind::Tiles, &roots[0]);
    let router_root = compute_component_root(ComponentKind::Router, &roots[1]);
    let geocoder_root = compute_component_root(ComponentKind::Geocoder, &roots[2]);
    if header.tile_root != tile_root
        || header.router_root != router_root
        || header.geocoder_root != geocoder_root
    {
        return Err(FormatError::new("component root mismatch in header"));
    }
    let index_root = compute_image_root(
        &tile_root,
        &router_root,
        &geocoder_root,
        &header.metadata_sha256,
        &header.region,
        &header.version,
    )?;
    if header.index_root != index_root {
        return Err(FormatError::new("image root mismatch in header"));
    }
    Ok(())
}

/// Parse and validate a header from a byte prefix (may contain trailing bytes).
pub fn read_header_from_bytes(bytes: &[u8]) -> Result<ImageHeader, FormatError> {
    if bytes.len() < HEADER_FIXED_LEN {
        return Err(FormatError::new("truncated scootiemap header"));
    }
    let mut r = Reader::new(bytes);
    let magic = r.take(8)?;
    if magic != SCOOTIEMAP_MAGIC {
        return Err(FormatError::new("bad scootiemap magic"));
    }
    let version = r.u32()?;
    if version != SCOOTIEMAP_VERSION {
        return Err(FormatError::new(format!(
            "unsupported scootiemap version {version}"
        )));
    }
    let flags = r.u32()?;
    if flags != 0 {
        return Err(FormatError::new("unsupported scootiemap flags"));
    }
    let file_len = r.u64()?;
    let header_len = r.u64()?;
    let tiles_data_offset = r.u64()?;
    let tiles_data_len = r.u64()?;
    let router_data_offset = r.u64()?;
    let router_data_len = r.u64()?;
    let geocoder_data_offset = r.u64()?;
    let geocoder_data_len = r.u64()?;
    let metadata_offset = r.u64()?;
    let metadata_len = r.u64()?;
    let index_offset = r.u64()?;
    let index_len = r.u64()?;
    let index_root = r.hash()?;
    let tile_root = r.hash()?;
    let router_root = r.hash()?;
    let geocoder_root = r.hash()?;
    let metadata_sha256 = r.hash()?;
    let geocoder_bin_len = r.u64()?;
    let geocoder_bin_sha256 = r.hash()?;
    let tiles_count = r.u64()?;
    let router_chunks_count = r.u64()?;
    let geocoder_chunks_count = r.u64()?;
    let region_len = r.u32()? as usize;
    let version_len = r.u32()? as usize;
    if region_len > MAX_REGION_LEN || version_len > MAX_REGION_LEN {
        return Err(FormatError::new("region/version length exceeds limit"));
    }
    let expected = expected_header_len(region_len, version_len)? as u64;
    if header_len != expected {
        return Err(FormatError::new(format!(
            "header_len {header_len} does not match expected {expected}"
        )));
    }
    if bytes.len() < header_len as usize {
        return Err(FormatError::new("header bytes truncated"));
    }
    let region_bytes = r.take(region_len)?;
    let region = std::str::from_utf8(region_bytes)
        .map_err(|_| FormatError::new("region is not valid UTF-8"))?
        .to_string();
    let version_bytes = r.take(version_len)?;
    let version = std::str::from_utf8(version_bytes)
        .map_err(|_| FormatError::new("version is not valid UTF-8"))?
        .to_string();
    let mut buckets = [[BucketDescriptor::EMPTY; BUCKET_COUNT]; COMPONENT_COUNT];
    for component_buckets in &mut buckets {
        for desc in component_buckets {
            desc.offset = r.u64()?;
            desc.compressed_len = r.u32()?;
            desc.raw_len = r.u32()?;
            desc.root = r.hash()?;
        }
    }
    if r.pos != header_len as usize {
        return Err(FormatError::new("header length mismatch after parsing"));
    }

    let header = ImageHeader {
        region,
        version,
        file_len,
        header_len,
        tiles_data_offset,
        tiles_data_len,
        router_data_offset,
        router_data_len,
        geocoder_data_offset,
        geocoder_data_len,
        metadata_offset,
        metadata_len,
        index_offset,
        index_len,
        index_root,
        tile_root,
        router_root,
        geocoder_root,
        metadata_sha256,
        geocoder_bin_len,
        geocoder_bin_sha256,
        tiles_count,
        router_chunks_count,
        geocoder_chunks_count,
        buckets,
    };
    validate_header_structure(&header)?;
    Ok(header)
}

fn read_header_from_handle(file: &mut File, actual_len: u64) -> Result<ImageHeader, FormatError> {
    if actual_len < HEADER_FIXED_LEN as u64 {
        return Err(FormatError::new("scootiemap file truncated before header"));
    }
    let mut prefix = [0u8; HEADER_FIXED_LEN];
    file.seek(SeekFrom::Start(0))
        .map_err(|e| FormatError::new(format!("seek header: {e}")))?;
    file.read_exact(&mut prefix)
        .map_err(|e| FormatError::new(format!("read header prefix: {e}")))?;
    if &prefix[0..8] != SCOOTIEMAP_MAGIC {
        return Err(FormatError::new("bad scootiemap magic"));
    }
    let header_len = read_u64_at(&prefix, 24)?;
    let file_len_field = read_u64_at(&prefix, 16)?;
    if file_len_field != actual_len {
        return Err(FormatError::new(format!(
            "file length mismatch: header {file_len_field}, actual {actual_len}"
        )));
    }
    if header_len < HEADER_FIXED_LEN as u64 || header_len > MAX_HEADER_LEN as u64 {
        return Err(FormatError::new("header_len out of bounds"));
    }
    let mut buf = vec![0u8; header_len as usize];
    file.seek(SeekFrom::Start(0))
        .map_err(|e| FormatError::new(format!("seek header: {e}")))?;
    file.read_exact(&mut buf)
        .map_err(|e| FormatError::new(format!("read header: {e}")))?;
    let header = read_header_from_bytes(&buf)?;
    if header.file_len != actual_len {
        return Err(FormatError::new("header file_len mismatch"));
    }
    Ok(header)
}

/// Read only the header of a `.scootiemap` file.
pub fn read_header_from_file(path: &Path) -> Result<ImageHeader, FormatError> {
    let mut file = File::open(path).map_err(|e| FormatError::new(format!("open map: {e}")))?;
    let actual_len = file
        .metadata()
        .map_err(|e| FormatError::new(format!("stat map: {e}")))?
        .len();
    read_header_from_handle(&mut file, actual_len)
}

// ---------------------------------------------------------------------------
// Bucket table serialization and parsing

fn serialize_bucket_table_parts(
    component: ComponentKind,
    bucket: usize,
    root: &[u8; 32],
    entries: &[IndexEntry],
) -> Result<Vec<u8>, FormatError> {
    if bucket >= BUCKET_COUNT {
        return Err(FormatError::new("bucket index out of range"));
    }
    let count =
        u32::try_from(entries.len()).map_err(|_| FormatError::new("too many bucket entries"))?;
    let mut out = Vec::with_capacity(BUCKET_TABLE_FIXED_LEN + entries.len() * CHUNK_ENTRY_LEN);
    out.extend_from_slice(BUCKET_TABLE_MAGIC);
    out.push(BUCKET_TABLE_VERSION);
    out.push(component.index() as u8);
    out.push(bucket as u8);
    out.push(0);
    out.extend_from_slice(root);
    push_u32(&mut out, count);
    for entry in entries {
        match entry {
            IndexEntry::Tile {
                key,
                data_offset,
                data_len,
                sha256,
            } => {
                out.push(0x01);
                out.push(key.z);
                push_u32(&mut out, key.x);
                push_u32(&mut out, key.y);
                push_u64(&mut out, *data_offset);
                push_u64(&mut out, *data_len);
                out.extend_from_slice(sha256);
            }
            IndexEntry::Chunk {
                id,
                section,
                ordinal,
                data_offset,
                data_len,
                raw_len,
                codec,
                sha256,
            } => {
                out.push(0x02);
                push_u64(&mut out, *id);
                out.push(*section);
                push_u32(&mut out, *ordinal);
                push_u64(&mut out, *data_offset);
                push_u64(&mut out, *data_len);
                push_u32(&mut out, *raw_len);
                out.push(*codec);
                out.extend_from_slice(sha256);
            }
        }
    }
    Ok(out)
}

fn serialize_bucket_table(table: &BucketTable) -> Result<Vec<u8>, FormatError> {
    serialize_bucket_table_parts(table.component, table.bucket, &table.root, &table.entries)
}

fn parse_bucket_table(bytes: &[u8]) -> Result<BucketTable, FormatError> {
    if bytes.len() < BUCKET_TABLE_FIXED_LEN {
        return Err(FormatError::new("truncated bucket table"));
    }
    let mut r = Reader::new(bytes);
    let magic = r.take(4)?;
    if magic != BUCKET_TABLE_MAGIC {
        return Err(FormatError::new("bad bucket table magic"));
    }
    let version = r.u8()?;
    if version != BUCKET_TABLE_VERSION {
        return Err(FormatError::new(format!(
            "unsupported bucket table version {version}"
        )));
    }
    let component_byte = r.u8()?;
    let component = ComponentKind::from_index(component_byte as usize)
        .ok_or_else(|| FormatError::new(format!("invalid component {component_byte}")))?;
    let bucket = r.u8()? as usize;
    if bucket >= BUCKET_COUNT {
        return Err(FormatError::new("bucket index out of range"));
    }
    let reserved = r.u8()?;
    if reserved != 0 {
        return Err(FormatError::new("bucket table reserved byte non-zero"));
    }
    let root = r.hash()?;
    let count = r.u32()? as usize;
    let min_entry = if component == ComponentKind::Tiles {
        TILE_ENTRY_LEN
    } else {
        CHUNK_ENTRY_LEN
    };
    let remaining = r.remaining();
    if count > remaining / min_entry {
        return Err(FormatError::new(
            "bucket table entry count exceeds remaining bytes",
        ));
    }
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let kind = r.u8()?;
        match kind {
            0x01 => {
                if component != ComponentKind::Tiles {
                    return Err(FormatError::new("tile entry in non-tile bucket table"));
                }
                let z = r.u8()?;
                let x = r.u32()?;
                let y = r.u32()?;
                let key = TileKey::new(z, x, y);
                let data_offset = r.u64()?;
                let data_len = r.u64()?;
                let digest = r.hash()?;
                entries.push(IndexEntry::Tile {
                    key,
                    data_offset,
                    data_len,
                    sha256: digest,
                });
            }
            0x02 => {
                if component == ComponentKind::Tiles {
                    return Err(FormatError::new("chunk entry in tile bucket table"));
                }
                let id = r.u64()?;
                let section = r.u8()?;
                let ordinal = r.u32()?;
                let data_offset = r.u64()?;
                let data_len = r.u64()?;
                let raw_len = r.u32()?;
                let codec = r.u8()?;
                let digest = r.hash()?;
                entries.push(IndexEntry::Chunk {
                    id,
                    section,
                    ordinal,
                    data_offset,
                    data_len,
                    raw_len,
                    codec,
                    sha256: digest,
                });
            }
            other => {
                return Err(FormatError::new(format!(
                    "invalid bucket entry kind {other}"
                )))
            }
        }
    }
    r.finish()?;

    // Verify canonical ordering and bucket assignment.
    match component {
        ComponentKind::Tiles => {
            let mut prev: Option<TileKey> = None;
            for entry in &entries {
                let IndexEntry::Tile { key, .. } = entry else {
                    unreachable!();
                };
                if bucket_of_tile(*key) != bucket {
                    return Err(FormatError::new("tile entry in wrong bucket"));
                }
                if let Some(prev_key) = prev {
                    if *key <= prev_key {
                        return Err(FormatError::new(
                            "tile bucket entries unsorted or duplicate",
                        ));
                    }
                }
                prev = Some(*key);
            }
        }
        ComponentKind::Router | ComponentKind::Geocoder => {
            let mut prev: Option<(u64, u8, u32)> = None;
            for entry in &entries {
                let IndexEntry::Chunk {
                    id,
                    section,
                    ordinal,
                    codec,
                    raw_len,
                    ..
                } = entry
                else {
                    unreachable!();
                };
                if bucket_of_chunk(*id) != bucket {
                    return Err(FormatError::new("chunk entry in wrong bucket"));
                }
                if component == ComponentKind::Router && !matches!(*section, 1..=6) {
                    return Err(FormatError::new("router chunk entry section must be 1..=6"));
                }
                if component == ComponentKind::Geocoder && *section > GEOCODER_SECTION_HEADER {
                    return Err(FormatError::new("geocoder chunk section out of range"));
                }
                if *raw_len > MAX_CHUNK_RAW_LEN {
                    return Err(FormatError::new("chunk raw_len exceeds limit"));
                }
                if *codec != CODEC_RAW && *codec != CODEC_ZSTD {
                    return Err(FormatError::new("chunk codec unsupported"));
                }
                let key = (*id, *section, *ordinal);
                if let Some(prev_key) = prev {
                    if key <= prev_key {
                        return Err(FormatError::new(
                            "chunk bucket entries unsorted or duplicate",
                        ));
                    }
                }
                prev = Some(key);
            }
        }
    }

    let computed = compute_bucket_root(component, bucket, &entries)?;
    if computed != root {
        return Err(FormatError::new("bucket table root mismatch"));
    }
    Ok(BucketTable {
        component,
        bucket,
        root,
        entries,
    })
}

fn validate_data_range(
    data_offset: u64,
    data_len: u64,
    section_offset: u64,
    section_len: u64,
    max_len: u64,
    what: &str,
) -> Result<(), FormatError> {
    if data_len > max_len {
        return Err(FormatError::new(format!(
            "{what} length {data_len} exceeds limit {max_len}"
        )));
    }
    let section_end = checked_range_end(section_offset, section_len, what)?;
    let end = checked_range_end(data_offset, data_len, what)?;
    if data_offset < section_offset || end > section_end {
        return Err(FormatError::new(format!(
            "{what} range outside component data section"
        )));
    }
    Ok(())
}

fn validate_bucket_table_against_header(
    header: &ImageHeader,
    table: &BucketTable,
) -> Result<(), FormatError> {
    let component = table.component;
    if table.bucket >= BUCKET_COUNT {
        return Err(FormatError::new("bucket index out of range"));
    }
    let desc = &header.buckets[component.index()][table.bucket];
    if table.root != desc.root {
        return Err(FormatError::new(format!(
            "{} bucket {} head descriptor root mismatch",
            component.name(),
            table.bucket
        )));
    }
    let (section_offset, section_len) = header.component_data_range(component);
    match component {
        ComponentKind::Tiles => {
            for entry in &table.entries {
                let IndexEntry::Tile {
                    key,
                    data_offset,
                    data_len,
                    ..
                } = entry
                else {
                    return Err(FormatError::new("non-tile entry in tile bucket"));
                };
                if bucket_of_tile(*key) != table.bucket {
                    return Err(FormatError::new("tile entry in wrong bucket"));
                }
                validate_data_range(
                    *data_offset,
                    *data_len,
                    section_offset,
                    section_len,
                    MAX_TILE_LEN,
                    "tile",
                )?;
            }
        }
        ComponentKind::Router | ComponentKind::Geocoder => {
            for entry in &table.entries {
                let IndexEntry::Chunk {
                    id,
                    section,
                    ordinal: _,
                    data_offset,
                    data_len,
                    raw_len,
                    codec,
                    ..
                } = entry
                else {
                    return Err(FormatError::new("non-chunk entry in chunk bucket"));
                };
                if bucket_of_chunk(*id) != table.bucket {
                    return Err(FormatError::new("chunk entry in wrong bucket"));
                }
                if component == ComponentKind::Router && !matches!(*section, 1..=6) {
                    return Err(FormatError::new("router chunk entry section must be 1..=6"));
                }
                if component == ComponentKind::Geocoder && *section > GEOCODER_SECTION_HEADER {
                    return Err(FormatError::new("geocoder chunk section out of range"));
                }
                if *raw_len > MAX_CHUNK_RAW_LEN {
                    return Err(FormatError::new("chunk raw_len exceeds limit"));
                }
                if *codec != CODEC_RAW && *codec != CODEC_ZSTD {
                    return Err(FormatError::new("chunk codec unsupported"));
                }
                if *data_len > MAX_CHUNK_COMPRESSED_LEN {
                    return Err(FormatError::new("chunk data_len exceeds limit"));
                }
                validate_data_range(
                    *data_offset,
                    *data_len,
                    section_offset,
                    section_len,
                    MAX_CHUNK_COMPRESSED_LEN,
                    "chunk",
                )?;
            }
        }
    }
    Ok(())
}

/// Parse/validate a compressed bucket table fetched from range bytes.
pub fn read_bucket_table_from_bytes(
    compressed: &[u8],
    header: &ImageHeader,
    component: ComponentKind,
    bucket: usize,
) -> Result<BucketTable, FormatError> {
    if bucket >= BUCKET_COUNT {
        return Err(FormatError::new("bucket index out of range"));
    }
    let desc = &header.buckets[component.index()][bucket];
    if desc.compressed_len == 0 {
        if !compressed.is_empty() {
            return Err(FormatError::new(
                "empty bucket descriptor but bytes were supplied",
            ));
        }
        let root = compute_bucket_root(component, bucket, &[])?;
        if root != desc.root {
            return Err(FormatError::new("empty bucket root mismatch"));
        }
        return Ok(BucketTable {
            component,
            bucket,
            root,
            entries: Vec::new(),
        });
    }
    if compressed.len() != desc.compressed_len as usize {
        return Err(FormatError::new(format!(
            "bucket table compressed length {} does not match descriptor {}",
            compressed.len(),
            desc.compressed_len
        )));
    }
    let raw = if compressed.len() == desc.raw_len as usize {
        compressed.to_vec()
    } else {
        zstd_decompress_exact(
            compressed,
            desc.raw_len as usize,
            MAX_BUCKET_TABLE_RAW,
            "bucket table",
        )?
    };
    let table = parse_bucket_table(&raw)?;
    if table.component != component || table.bucket != bucket {
        return Err(FormatError::new(
            "bucket table component/bucket does not match requested",
        ));
    }
    validate_bucket_table_against_header(header, &table)?;
    Ok(table)
}

fn read_bucket_table_from_handle(
    file: &mut File,
    header: &ImageHeader,
    component: ComponentKind,
    bucket: usize,
) -> Result<BucketTable, FormatError> {
    if bucket >= BUCKET_COUNT {
        return Err(FormatError::new("bucket index out of range"));
    }
    let desc = &header.buckets[component.index()][bucket];
    if desc.compressed_len == 0 {
        return read_bucket_table_from_bytes(&[], header, component, bucket);
    }
    let mut buf = vec![0u8; desc.compressed_len as usize];
    file.seek(SeekFrom::Start(desc.offset))
        .map_err(|e| FormatError::new(format!("seek bucket table: {e}")))?;
    file.read_exact(&mut buf)
        .map_err(|e| FormatError::new(format!("read bucket table: {e}")))?;
    read_bucket_table_from_bytes(&buf, header, component, bucket)
}

/// Range-read one compressed bucket table from a `.scootiemap` file.
pub fn read_bucket_table_from_file(
    path: &Path,
    header: &ImageHeader,
    component: ComponentKind,
    bucket: usize,
) -> Result<BucketTable, FormatError> {
    let mut file = File::open(path).map_err(|e| FormatError::new(format!("open map: {e}")))?;
    read_bucket_table_from_handle(&mut file, header, component, bucket)
}

fn read_all_bucket_tables(
    file: &mut File,
    header: &ImageHeader,
) -> Result<[Vec<BucketTable>; COMPONENT_COUNT], FormatError> {
    let mut buckets: [Vec<BucketTable>; COMPONENT_COUNT] =
        std::array::from_fn(|_| Vec::with_capacity(BUCKET_COUNT));
    for component in ComponentKind::ALL {
        for bucket in 0..BUCKET_COUNT {
            buckets[component.index()].push(read_bucket_table_from_handle(
                file, header, component, bucket,
            )?);
        }
    }
    Ok(buckets)
}

fn validate_index_consistency(
    header: &ImageHeader,
    tables: &[Vec<BucketTable>; COMPONENT_COUNT],
) -> Result<(), FormatError> {
    let mut counts = [0u64; COMPONENT_COUNT];
    for component in ComponentKind::ALL {
        let list = &tables[component.index()];
        if list.len() != BUCKET_COUNT {
            return Err(FormatError::new("bucket table list has wrong length"));
        }
        for (bucket, table) in list.iter().enumerate() {
            if table.component != component || table.bucket != bucket {
                return Err(FormatError::new("bucket table component/bucket mismatch"));
            }
            validate_bucket_table_against_header(header, table)?;
            let computed = compute_bucket_root(component, bucket, &table.entries)?;
            if computed != table.root {
                return Err(FormatError::new("bucket table root mismatch"));
            }
            counts[component.index()] += table.entries.len() as u64;
        }
    }
    if counts[ComponentKind::Tiles.index()] != header.tiles_count {
        return Err(FormatError::new(format!(
            "tile count {} does not match header {}",
            counts[ComponentKind::Tiles.index()],
            header.tiles_count
        )));
    }
    if counts[ComponentKind::Router.index()] != header.router_chunks_count {
        return Err(FormatError::new("router chunk count does not match header"));
    }
    if counts[ComponentKind::Geocoder.index()] != header.geocoder_chunks_count {
        return Err(FormatError::new(
            "geocoder chunk count does not match header",
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Reading payloads

fn read_range_alloc(
    file: &mut File,
    offset: u64,
    len: u64,
    max_len: u64,
    label: &str,
) -> Result<Vec<u8>, FormatError> {
    if len > max_len {
        return Err(FormatError::new(format!(
            "{label} length {len} exceeds limit {max_len}"
        )));
    }
    let size =
        usize::try_from(len).map_err(|_| FormatError::new(format!("{label} length too large")))?;
    let mut buf = vec![0u8; size];
    if size > 0 {
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| FormatError::new(format!("seek {label}: {e}")))?;
        file.read_exact(&mut buf)
            .map_err(|e| FormatError::new(format!("read {label}: {e}")))?;
    }
    Ok(buf)
}

fn hash_file(path: &Path) -> Result<[u8; 32], FormatError> {
    let mut file = File::open(path).map_err(|e| FormatError::new(format!("open map: {e}")))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| FormatError::new(format!("read map: {e}")))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

fn summary_from_header(header: &ImageHeader, file_sha256: [u8; 32]) -> ImageSummary {
    ImageSummary {
        file_len: header.file_len,
        file_sha256,
        root: header.index_root,
        header_len: header.header_len,
        index_offset: header.index_offset,
        index_len: header.index_len,
        tiles_count: header.tiles_count,
        router_chunks_count: header.router_chunks_count,
        geocoder_chunks_count: header.geocoder_chunks_count,
        tile_root: header.tile_root,
        router_root: header.router_root,
        geocoder_root: header.geocoder_root,
    }
}

// ---------------------------------------------------------------------------
// Writing

/// Deterministically write a `.scootiemap` container.
///
/// Tiles are sorted by `(z, x, y)` and must have unique keys. Router chunks
/// are sorted by id and must have unique ids. When `geocoder_pack` is set the
/// geocoder component stores one raw `SCRGEO1` pack chunk and the header
/// geocoder length/hash describe its canonical materialized SMGC v1 bytes;
/// otherwise geocoder chunks are derived from `geocoder_bin` via
/// [`encode_geocoder_chunks`]. No timestamps or host state are recorded, so
/// identical inputs produce byte-identical output.
pub fn write_scootiemap(path: &Path, builder: &ImageBuilder) -> Result<ImageSummary, FormatError> {
    let header_len = expected_header_len(builder.region.len(), builder.version.len())?;

    // Validate and sort tiles.
    let mut tiles: Vec<&TileBlob> = builder.tiles.iter().collect();
    tiles.sort_by_key(|tile| tile.key);
    for pair in tiles.windows(2) {
        if pair[0].key == pair[1].key {
            return Err(FormatError::new(format!(
                "duplicate tile key z={} x={} y={}",
                pair[0].key.z, pair[0].key.x, pair[0].key.y
            )));
        }
    }

    // Validate and sort router chunks.
    let mut router_chunks: Vec<&ComponentChunk> = builder.router_chunks.iter().collect();
    router_chunks.sort_by_key(|chunk| chunk.id);
    for pair in router_chunks.windows(2) {
        if pair[0].id == pair[1].id {
            return Err(FormatError::new(format!(
                "duplicate router chunk id {}",
                pair[0].id
            )));
        }
    }
    for chunk in &router_chunks {
        if !matches!(chunk.section, 1..=6) {
            return Err(FormatError::new(format!(
                "router chunk {} has invalid section {} (expected 1..=6)",
                chunk.id, chunk.section
            )));
        }
        if chunk.bytes.len() as u64 > MAX_CHUNK_COMPRESSED_LEN {
            return Err(FormatError::new("router chunk stored bytes exceed limit"));
        }
        decode_chunk_payload(chunk)?;
    }

    // Encode geocoder chunks (single raw pack chunk or legacy CDC chunks).
    let (mut geocoder_chunks, geocoder_bin_len, geocoder_bin_sha256) =
        if let Some(pack) = &builder.geocoder_pack {
            let (chunk, canonical) = geocoder_pack_chunk(pack)?;
            (vec![chunk], canonical.len() as u64, sha256(&canonical))
        } else {
            let chunks = encode_geocoder_chunks(&builder.geocoder_bin)?;
            (
                chunks,
                builder.geocoder_bin.len() as u64,
                sha256(&builder.geocoder_bin),
            )
        };
    geocoder_chunks.sort_by_key(|chunk| (chunk.section, chunk.ordinal));
    for chunk in &geocoder_chunks {
        if chunk.bytes.len() as u64 > MAX_CHUNK_COMPRESSED_LEN {
            return Err(FormatError::new("geocoder chunk stored bytes exceed limit"));
        }
    }

    let metadata_sha256 = sha256(&builder.metadata);

    let mut all_entries: Vec<Vec<IndexEntry>> = (0..COMPONENT_COUNT * BUCKET_COUNT)
        .map(|_| Vec::new())
        .collect();
    let file = File::create(path).map_err(|e| FormatError::new(format!("create map: {e}")))?;
    let mut writer = BufWriter::new(file);
    writer
        .write_all(&vec![0u8; header_len])
        .map_err(|e| FormatError::new(format!("write header placeholder: {e}")))?;
    let mut offset = header_len as u64;

    // Tiles section.
    let tiles_data_offset = offset;
    for tile in &tiles {
        let data_offset = offset;
        writer
            .write_all(&tile.bytes)
            .map_err(|e| FormatError::new(format!("write tile: {e}")))?;
        let data_len = tile.bytes.len() as u64;
        offset = offset
            .checked_add(data_len)
            .ok_or_else(|| FormatError::new("file length overflow"))?;
        let digest = sha256(&tile.bytes);
        let bucket = bucket_of_tile(tile.key);
        all_entries[ComponentKind::Tiles.index() * BUCKET_COUNT + bucket].push(IndexEntry::Tile {
            key: tile.key,
            data_offset,
            data_len,
            sha256: digest,
        });
    }
    let tiles_data_len = offset - tiles_data_offset;

    // Router section.
    let router_data_offset = offset;
    for chunk in &router_chunks {
        let data_offset = offset;
        writer
            .write_all(&chunk.bytes)
            .map_err(|e| FormatError::new(format!("write router chunk: {e}")))?;
        let data_len = chunk.bytes.len() as u64;
        offset = offset
            .checked_add(data_len)
            .ok_or_else(|| FormatError::new("file length overflow"))?;
        let bucket = bucket_of_chunk(chunk.id);
        all_entries[ComponentKind::Router.index() * BUCKET_COUNT + bucket].push(
            IndexEntry::Chunk {
                id: chunk.id,
                section: chunk.section,
                ordinal: chunk.ordinal,
                data_offset,
                data_len,
                raw_len: chunk.raw_len,
                codec: chunk.codec,
                sha256: chunk.sha256,
            },
        );
    }
    let router_data_len = offset - router_data_offset;

    // Geocoder section.
    let geocoder_data_offset = offset;
    for chunk in &geocoder_chunks {
        let data_offset = offset;
        writer
            .write_all(&chunk.bytes)
            .map_err(|e| FormatError::new(format!("write geocoder chunk: {e}")))?;
        let data_len = chunk.bytes.len() as u64;
        offset = offset
            .checked_add(data_len)
            .ok_or_else(|| FormatError::new("file length overflow"))?;
        let bucket = bucket_of_chunk(chunk.id);
        all_entries[ComponentKind::Geocoder.index() * BUCKET_COUNT + bucket].push(
            IndexEntry::Chunk {
                id: chunk.id,
                section: chunk.section,
                ordinal: chunk.ordinal,
                data_offset,
                data_len,
                raw_len: chunk.raw_len,
                codec: chunk.codec,
                sha256: chunk.sha256,
            },
        );
    }
    let geocoder_data_len = offset - geocoder_data_offset;

    // Metadata section.
    let metadata_offset = offset;
    writer
        .write_all(&builder.metadata)
        .map_err(|e| FormatError::new(format!("write metadata: {e}")))?;
    offset = offset
        .checked_add(builder.metadata.len() as u64)
        .ok_or_else(|| FormatError::new("file length overflow"))?;
    let metadata_len = offset - metadata_offset;

    // Index section: bucket tables in component/bucket order.
    let index_offset = offset;
    let mut buckets = [[BucketDescriptor::EMPTY; BUCKET_COUNT]; COMPONENT_COUNT];
    for component in ComponentKind::ALL {
        for (bucket, entries) in all_entries
            [component.index() * BUCKET_COUNT..(component.index() + 1) * BUCKET_COUNT]
            .iter_mut()
            .enumerate()
        {
            if component == ComponentKind::Tiles {
                entries.sort_by_key(|entry| match entry {
                    IndexEntry::Tile { key, .. } => *key,
                    IndexEntry::Chunk { .. } => {
                        unreachable!("tiles bucket holds only tile entries")
                    }
                });
            } else {
                entries.sort_by_key(|entry| match entry {
                    IndexEntry::Chunk {
                        id,
                        section,
                        ordinal,
                        ..
                    } => (*id, *section, *ordinal),
                    IndexEntry::Tile { .. } => {
                        unreachable!("chunk bucket holds only chunk entries")
                    }
                });
            }
            let root = compute_bucket_root(component, bucket, entries)?;
            if entries.is_empty() {
                buckets[component.index()][bucket] = BucketDescriptor {
                    offset: 0,
                    compressed_len: 0,
                    raw_len: 0,
                    root,
                };
                continue;
            }
            let raw = serialize_bucket_table_parts(component, bucket, &root, entries)?;
            if raw.len() > MAX_BUCKET_TABLE_RAW {
                return Err(FormatError::new("bucket table exceeds raw size limit"));
            }
            let raw_len =
                u32::try_from(raw.len()).map_err(|_| FormatError::new("bucket table too large"))?;
            let table_offset = offset;
            writer
                .write_all(&raw)
                .map_err(|e| FormatError::new(format!("write bucket table: {e}")))?;
            offset = offset
                .checked_add(raw.len() as u64)
                .ok_or_else(|| FormatError::new("file length overflow"))?;
            buckets[component.index()][bucket] = BucketDescriptor {
                offset: table_offset,
                compressed_len: raw_len,
                raw_len,
                root,
            };
        }
    }
    let index_len = offset - index_offset;

    let mut component_roots = [[0u8; 32]; COMPONENT_COUNT];
    for component in ComponentKind::ALL {
        let mut root_array = [[0u8; 32]; BUCKET_COUNT];
        for bucket in 0..BUCKET_COUNT {
            root_array[bucket] = buckets[component.index()][bucket].root;
        }
        component_roots[component.index()] = compute_component_root(component, &root_array);
    }
    let index_root = compute_image_root(
        &component_roots[ComponentKind::Tiles.index()],
        &component_roots[ComponentKind::Router.index()],
        &component_roots[ComponentKind::Geocoder.index()],
        &metadata_sha256,
        &builder.region,
        &builder.version,
    )?;

    let header = ImageHeader {
        region: builder.region.clone(),
        version: builder.version.clone(),
        file_len: offset,
        header_len: header_len as u64,
        tiles_data_offset,
        tiles_data_len,
        router_data_offset,
        router_data_len,
        geocoder_data_offset,
        geocoder_data_len,
        metadata_offset,
        metadata_len,
        index_offset,
        index_len,
        index_root,
        tile_root: component_roots[ComponentKind::Tiles.index()],
        router_root: component_roots[ComponentKind::Router.index()],
        geocoder_root: component_roots[ComponentKind::Geocoder.index()],
        metadata_sha256,
        geocoder_bin_len,
        geocoder_bin_sha256,
        tiles_count: tiles.len() as u64,
        router_chunks_count: router_chunks.len() as u64,
        geocoder_chunks_count: geocoder_chunks.len() as u64,
        buckets,
    };
    let header_bytes = serialize_header(&header)?;
    writer
        .seek(SeekFrom::Start(0))
        .map_err(|e| FormatError::new(format!("seek header: {e}")))?;
    writer
        .write_all(&header_bytes)
        .map_err(|e| FormatError::new(format!("write header: {e}")))?;
    writer
        .flush()
        .map_err(|e| FormatError::new(format!("flush map: {e}")))?;
    drop(writer);

    let actual_len = fs::metadata(path)
        .map_err(|e| FormatError::new(format!("stat map: {e}")))?
        .len();
    if actual_len != header.file_len {
        return Err(FormatError::new("written file length mismatch"));
    }
    let file_sha256 = hash_file(path)?;
    Ok(summary_from_header(&header, file_sha256))
}

// ---------------------------------------------------------------------------
// Full decode / verify / index APIs

/// Read and fully validate a `.scootiemap` file.
pub fn read_scootiemap(path: &Path) -> Result<DecodedImage, FormatError> {
    let mut file = File::open(path).map_err(|e| FormatError::new(format!("open map: {e}")))?;
    let actual_len = file
        .metadata()
        .map_err(|e| FormatError::new(format!("stat map: {e}")))?
        .len();
    let header = read_header_from_handle(&mut file, actual_len)?;
    let tables = read_all_bucket_tables(&mut file, &header)?;
    validate_index_consistency(&header, &tables)?;

    let metadata = read_range_alloc(
        &mut file,
        header.metadata_offset,
        header.metadata_len,
        MAX_METADATA_LEN,
        "metadata",
    )?;
    if sha256(&metadata) != header.metadata_sha256 {
        return Err(FormatError::new("metadata SHA-256 mismatch"));
    }

    let mut tiles = Vec::new();
    for entry in tables[ComponentKind::Tiles.index()]
        .iter()
        .flat_map(|table| table.entries.iter())
    {
        let IndexEntry::Tile {
            key,
            data_offset,
            data_len,
            sha256: expected,
        } = entry
        else {
            return Err(FormatError::new("non-tile entry in tile bucket"));
        };
        let bytes = read_range_alloc(&mut file, *data_offset, *data_len, MAX_TILE_LEN, "tile")?;
        if sha256(&bytes) != *expected {
            return Err(FormatError::new(format!(
                "tile SHA-256 mismatch at z={} x={} y={}",
                key.z, key.x, key.y
            )));
        }
        tiles.push(TileBlob { key: *key, bytes });
    }
    tiles.sort_by_key(|tile| tile.key);

    let mut router_chunks = Vec::new();
    for entry in tables[ComponentKind::Router.index()]
        .iter()
        .flat_map(|table| table.entries.iter())
    {
        let IndexEntry::Chunk {
            id,
            section,
            ordinal,
            data_offset,
            data_len,
            raw_len,
            codec,
            sha256: digest,
        } = entry
        else {
            return Err(FormatError::new("non-chunk entry in router bucket"));
        };
        let bytes = read_range_alloc(
            &mut file,
            *data_offset,
            *data_len,
            MAX_CHUNK_COMPRESSED_LEN,
            "router chunk",
        )?;
        let chunk = ComponentChunk {
            id: *id,
            bytes,
            raw_len: *raw_len,
            sha256: *digest,
            codec: *codec,
            section: *section,
            ordinal: *ordinal,
        };
        decode_chunk_payload(&chunk)?;
        router_chunks.push(chunk);
    }
    router_chunks.sort_by_key(|chunk| chunk.id);

    let mut geocoder_chunks = Vec::new();
    for entry in tables[ComponentKind::Geocoder.index()]
        .iter()
        .flat_map(|table| table.entries.iter())
    {
        let IndexEntry::Chunk {
            id,
            section,
            ordinal,
            data_offset,
            data_len,
            raw_len,
            codec,
            sha256: digest,
        } = entry
        else {
            return Err(FormatError::new("non-chunk entry in geocoder bucket"));
        };
        let bytes = read_range_alloc(
            &mut file,
            *data_offset,
            *data_len,
            MAX_CHUNK_COMPRESSED_LEN,
            "geocoder chunk",
        )?;
        geocoder_chunks.push(ComponentChunk {
            id: *id,
            bytes,
            raw_len: *raw_len,
            sha256: *digest,
            codec: *codec,
            section: *section,
            ordinal: *ordinal,
        });
    }
    geocoder_chunks.sort_by_key(|chunk| (chunk.section, chunk.ordinal));

    let raw_pack_chunks = geocoder_chunks
        .iter()
        .filter(|chunk| chunk.codec == CODEC_RAW && chunk.bytes.starts_with(GEOCODER_PACK_MAGIC))
        .count();
    let (geocoder_bin, geocoder_pack) = if raw_pack_chunks > 0 {
        if geocoder_chunks.len() != 1 || raw_pack_chunks != 1 {
            return Err(FormatError::new(
                "raw geocoder pack must be the only geocoder chunk",
            ));
        }
        let chunk = &geocoder_chunks[0];
        let pack = decode_chunk_payload(chunk)?;
        let canonical = materialize_smgc_v1(&pack)?;
        if canonical.len() as u64 != header.geocoder_bin_len {
            return Err(FormatError::new(
                "materialized geocoder.bin length mismatch",
            ));
        }
        if sha256(&canonical) != header.geocoder_bin_sha256 {
            return Err(FormatError::new(
                "materialized geocoder.bin SHA-256 mismatch",
            ));
        }
        (canonical, Some(pack))
    } else {
        let geocoder_bin = decode_geocoder_chunks(&geocoder_chunks)?;
        if geocoder_bin.len() as u64 != header.geocoder_bin_len {
            return Err(FormatError::new(
                "reconstructed geocoder.bin length mismatch",
            ));
        }
        if sha256(&geocoder_bin) != header.geocoder_bin_sha256 {
            return Err(FormatError::new(
                "reconstructed geocoder.bin SHA-256 mismatch",
            ));
        }
        (geocoder_bin, None)
    };

    let file_sha256 = hash_file(path)?;
    let summary = summary_from_header(&header, file_sha256);
    Ok(DecodedImage {
        region: header.region.clone(),
        version: header.version.clone(),
        tiles,
        router_chunks,
        geocoder_bin,
        geocoder_pack,
        metadata,
        summary,
    })
}

/// Validate every header field, bucket table, root, hash, and payload.
pub fn verify_scootiemap(path: &Path) -> Result<ImageSummary, FormatError> {
    read_scootiemap(path).map(|decoded| decoded.summary)
}

/// Read the header and all bucket tables from a `.scootiemap` file.
pub fn read_index_from_file(path: &Path) -> Result<ImageIndex, FormatError> {
    let mut file = File::open(path).map_err(|e| FormatError::new(format!("open map: {e}")))?;
    let actual_len = file
        .metadata()
        .map_err(|e| FormatError::new(format!("stat map: {e}")))?
        .len();
    let header = read_header_from_handle(&mut file, actual_len)?;
    let buckets = read_all_bucket_tables(&mut file, &header)?;
    validate_index_consistency(&header, &buckets)?;
    Ok(ImageIndex { header, buckets })
}

/// Alias for [`read_index_from_file`] used when materializing an installed map.
pub fn load_installed_index_from_scootiemap(path: &Path) -> Result<ImageIndex, FormatError> {
    read_index_from_file(path)
}

/// Write an installed content index file (header + all bucket leaf tables).
pub fn write_index_file(path: &Path, index: &ImageIndex) -> Result<(), FormatError> {
    // Validate header structure and root consistency, and normalize header bytes.
    let header_bytes = serialize_header(&index.header)?;
    let header = read_header_from_bytes(&header_bytes)?;
    validate_index_consistency(&header, &index.buckets)?;

    let header_len_u32 = u32::try_from(header_bytes.len())
        .map_err(|_| FormatError::new("header too long for index file"))?;
    let mut out = Vec::new();
    out.extend_from_slice(INDEX_FILE_MAGIC);
    push_u32(&mut out, INDEX_FILE_VERSION);
    push_u32(&mut out, 0);
    push_u32(&mut out, header_len_u32);
    out.extend_from_slice(&header_bytes);
    for component in ComponentKind::ALL {
        for table in index.buckets[component.index()].iter().take(BUCKET_COUNT) {
            if table.entries.is_empty() {
                push_u32(&mut out, 0);
                push_u32(&mut out, 0);
                continue;
            }
            let raw = serialize_bucket_table(table)?;
            if raw.len() > MAX_BUCKET_TABLE_RAW {
                return Err(FormatError::new("bucket table exceeds raw size limit"));
            }
            let raw_len =
                u32::try_from(raw.len()).map_err(|_| FormatError::new("bucket table too large"))?;
            push_u32(&mut out, raw_len);
            push_u32(&mut out, raw_len);
            out.extend_from_slice(&raw);
        }
    }
    fs::write(path, out).map_err(|e| FormatError::new(format!("write index file: {e}")))
}

/// Read and validate an installed content index file.
pub fn read_index_file(path: &Path) -> Result<ImageIndex, FormatError> {
    let data = fs::read(path).map_err(|e| FormatError::new(format!("read index file: {e}")))?;
    let mut r = Reader::new(&data);
    let magic = r.take(8)?;
    if magic != INDEX_FILE_MAGIC {
        return Err(FormatError::new("bad index file magic"));
    }
    let version = r.u32()?;
    if version != INDEX_FILE_VERSION {
        return Err(FormatError::new(format!(
            "unsupported index file version {version}"
        )));
    }
    let flags = r.u32()?;
    if flags != 0 {
        return Err(FormatError::new("unsupported index file flags"));
    }
    let header_len = r.u32()? as usize;
    if !(HEADER_FIXED_LEN..=MAX_HEADER_LEN).contains(&header_len) {
        return Err(FormatError::new("index header length out of bounds"));
    }
    let header_bytes = r.take(header_len)?;
    let header = read_header_from_bytes(header_bytes)?;
    let mut buckets: [Vec<BucketTable>; COMPONENT_COUNT] =
        std::array::from_fn(|_| Vec::with_capacity(BUCKET_COUNT));
    for component in ComponentKind::ALL {
        for bucket in 0..BUCKET_COUNT {
            let compressed_len = r.u32()? as usize;
            let raw_len = r.u32()? as usize;
            if compressed_len == 0 {
                if raw_len != 0 {
                    return Err(FormatError::new("empty index bucket has non-zero raw_len"));
                }
                let root = compute_bucket_root(component, bucket, &[])?;
                if root != header.buckets[component.index()][bucket].root {
                    return Err(FormatError::new("empty index bucket root mismatch"));
                }
                buckets[component.index()].push(BucketTable {
                    component,
                    bucket,
                    root,
                    entries: Vec::new(),
                });
                continue;
            }
            if compressed_len > MAX_BUCKET_TABLE_COMPRESSED || raw_len > MAX_BUCKET_TABLE_RAW {
                return Err(FormatError::new("index bucket table size out of bounds"));
            }
            let stored = r.take(compressed_len)?;
            let raw = if compressed_len == raw_len {
                stored.to_vec()
            } else {
                zstd_decompress_exact(stored, raw_len, MAX_BUCKET_TABLE_RAW, "index bucket table")?
            };
            let table = parse_bucket_table(&raw)?;
            if table.component != component || table.bucket != bucket {
                return Err(FormatError::new(
                    "index bucket table component/bucket mismatch",
                ));
            }
            validate_bucket_table_against_header(&header, &table)?;
            buckets[component.index()].push(table);
        }
    }
    r.finish()?;
    validate_index_consistency(&header, &buckets)?;
    Ok(ImageIndex { header, buckets })
}

/// Compare installed bucket roots against a target header.
///
/// Returns `(component, bucket)` pairs whose roots differ, ordered by component
/// and bucket index.
pub fn compare_bucket_roots(
    local: &ImageIndex,
    target: &ImageHeader,
) -> Vec<(ComponentKind, usize)> {
    let mut out = Vec::new();
    for component in ComponentKind::ALL {
        for bucket in 0..BUCKET_COUNT {
            let local_root = local.buckets[component.index()][bucket].root;
            let target_root = target.buckets[component.index()][bucket].root;
            if local_root != target_root {
                out.push((component, bucket));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_known_vector() {
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn gear_cdc_ranges_cover_input() {
        let data: Vec<u8> = (0..100_000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect();
        let ranges = cdc_chunk_ranges(&data);
        assert_eq!(ranges.first().unwrap().0, 0);
        assert_eq!(ranges.last().unwrap().1, data.len());
        for pair in ranges.windows(2) {
            assert_eq!(pair[0].1, pair[1].0);
            assert!(pair[0].1 - pair[0].0 <= GEOCODER_CDC_MAX);
        }
    }
}
