//! Base pack, manifest, bucket Merkle hashing, and record-level delta layers.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::codec::RawRecord;
use crate::delta;
use crate::model::RecordKind;
use crate::pack2;
use crate::{FormatError, FORMAT_VERSION};

pub use crate::pack2::BASE_MAGIC_V2;

pub const BASE_MAGIC: &[u8; 8] = b"SCRPACK1";
pub const DELTA_MAGIC: &[u8; 8] = b"SCRDLT01";
pub const BUCKET_COUNT: usize = 64;
pub const DELTA_CODEC_ZLIB: u8 = 1;
pub const DELTA_CODEC_ZSTD: u8 = 2;
const MAX_DELTA_RAW: usize = 1_000_000_000;
const DELTA_ZSTD_LEVEL: i32 = 19;

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex(&sha256(data))
}

pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

pub fn unhex(text: &str) -> Result<Vec<u8>, FormatError> {
    if !text.len().is_multiple_of(2) {
        return Err(FormatError::new("odd hex length"));
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        let hi = hex_digit(pair[0])?;
        let lo = hex_digit(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_digit(byte: u8) -> Result<u8, FormatError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(FormatError::new("invalid hex digit")),
    }
}

/// Deterministic content-derived 64-bit key. Collisions are checked by the map generator.
pub fn stable_key(tag: &[u8], parts: &[&[u8]]) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update((tag.len() as u64).to_le_bytes());
    hasher.update(tag);
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&digest[..8]);
    let key = u64::from_le_bytes(raw);
    if key == 0 {
        1
    } else {
        key
    }
}

pub fn content_key(tag: &[u8], content: &[u8]) -> u64 {
    stable_key(tag, &[content])
}

pub fn record_order(record: &RawRecord) -> (u8, u64) {
    (record.kind as u8, record.key)
}

pub fn sort_records(records: &mut [RawRecord]) {
    records.sort_by_key(record_order);
}

fn canonical_stream(records: &[RawRecord]) -> Result<Vec<u8>, FormatError> {
    let mut out = Vec::new();
    let mut previous: Option<(u8, u64)> = None;
    for record in records {
        let order = record_order(record);
        if let Some(prev) = previous {
            if order == prev {
                return Err(FormatError::new(format!(
                    "duplicate record kind={} key={}",
                    record.kind as u8, record.key
                )));
            }
            if order < prev {
                return Err(FormatError::new("records are not sorted by (kind, key)"));
            }
        }
        previous = Some(order);
        out.push(record.kind as u8);
        out.extend_from_slice(&record.key.to_le_bytes());
        out.extend_from_slice(&(record.payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&record.payload);
    }
    Ok(out)
}

pub fn root_hash(records: &[RawRecord]) -> Result<[u8; 32], FormatError> {
    let mut sorted = records.to_vec();
    sort_records(&mut sorted);
    let stream = canonical_stream(&sorted)?;
    Ok(sha256(&stream))
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordCounts {
    pub name: u64,
    pub node: u64,
    pub edge: u64,
    pub geometry: u64,
    pub via_restriction: u64,
    pub spatial: u64,
}

impl RecordCounts {
    pub fn from_records(records: &[RawRecord]) -> Self {
        let mut counts = Self::default();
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
        counts
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format_version: u32,
    pub region: String,
    pub version: String,
    pub config_hash: String,
    pub input_hash: String,
    pub root_hash: String,
    pub base_sha256: String,
    pub counts: RecordCounts,
    /// `bucket_roots[kind.index()][bucket]`, 64 hex-char SHA-256 per bucket.
    pub bucket_roots: Vec<Vec<String>>,
}

pub fn bucket_of(key: u64) -> usize {
    (key % BUCKET_COUNT as u64) as usize
}

pub fn bucket_digests(
    records: &[RawRecord],
    kind: RecordKind,
    bucket: usize,
) -> Vec<(u64, [u8; 32])> {
    let mut result: Vec<(u64, [u8; 32])> = records
        .iter()
        .filter(|r| r.kind == kind && bucket_of(r.key) == bucket)
        .map(|r| (r.key, sha256(&r.payload)))
        .collect();
    result.sort_by_key(|(key, _)| *key);
    result
}

pub fn bucket_root(records: &[RawRecord], kind: RecordKind, bucket: usize) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for (key, digest) in bucket_digests(records, kind, bucket) {
        hasher.update(key.to_le_bytes());
        hasher.update(digest);
    }
    hasher.finalize().into()
}

pub fn bucket_roots(records: &[RawRecord]) -> Vec<Vec<String>> {
    RecordKind::ALL
        .iter()
        .map(|kind| {
            (0..BUCKET_COUNT)
                .map(|bucket| hex(&bucket_root(records, *kind, bucket)))
                .collect()
        })
        .collect()
}

pub fn manifest(
    region: &str,
    version: &str,
    config_hash: &str,
    input_hash: &str,
    records: &[RawRecord],
    base_sha256: &str,
) -> Result<Manifest, FormatError> {
    let mut sorted = records.to_vec();
    sort_records(&mut sorted);
    let root = root_hash(&sorted)?;
    Ok(Manifest {
        format_version: FORMAT_VERSION,
        region: region.to_string(),
        version: version.to_string(),
        config_hash: config_hash.to_string(),
        input_hash: input_hash.to_string(),
        root_hash: hex(&root),
        base_sha256: base_sha256.to_string(),
        counts: RecordCounts::from_records(&sorted),
        bucket_roots: bucket_roots(&sorted),
    })
}

#[derive(Clone, Debug)]
pub struct PackSummary {
    pub root_hash: [u8; 32],
    pub file_sha256: [u8; 32],
    pub counts: RecordCounts,
}

pub fn write_base_pack(path: &Path, records: &[RawRecord]) -> Result<PackSummary, FormatError> {
    let mut sorted: Vec<&RawRecord> = records.iter().collect();
    sorted.sort_by_key(|r| record_order(r));
    let mut hasher = Sha256::new();
    let mut previous: Option<(u8, u64)> = None;
    let mut counts = RecordCounts::default();
    for rec in &sorted {
        let order = record_order(rec);
        if let Some(prev) = previous {
            if order == prev {
                return Err(FormatError::new(format!(
                    "duplicate record kind={} key={}",
                    rec.kind as u8, rec.key
                )));
            }
        }
        previous = Some(order);
        hasher.update([rec.kind as u8]);
        hasher.update(rec.key.to_le_bytes());
        hasher.update((rec.payload.len() as u32).to_le_bytes());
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
    let root: [u8; 32] = hasher.finalize().into();
    let mut file = pack2::encode_pack(&sorted)?;
    let file_hash = sha256(&file);
    file.extend_from_slice(&file_hash);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| FormatError::new(format!("create dir: {e}")))?;
    }
    fs::write(path, &file).map_err(|e| FormatError::new(format!("write base pack: {e}")))?;
    Ok(PackSummary {
        root_hash: root,
        file_sha256: file_hash,
        counts,
    })
}

pub fn read_base_pack_files(path: &Path) -> Result<(Vec<RawRecord>, PackSummary), FormatError> {
    let data = fs::read(path).map_err(|e| FormatError::new(format!("read base pack: {e}")))?;
    if data.len() < 8 {
        return Err(FormatError::new("base pack is too short"));
    }
    if &data[..8] == BASE_MAGIC_V2 {
        return pack2::decode_pack(&data);
    }
    if data.len() < 8 + 4 + 4 + 32 {
        return Err(FormatError::new("base pack is too short"));
    }
    if &data[..8] != BASE_MAGIC {
        return Err(FormatError::new("bad base pack magic"));
    }
    let version = u32::from_le_bytes(data[8..12].try_into().unwrap());
    if version != FORMAT_VERSION {
        return Err(FormatError::new(format!(
            "unsupported base pack version {version}"
        )));
    }
    let count = u32::from_le_bytes(data[12..16].try_into().unwrap()) as usize;
    let body_end = data.len() - 32;
    let expected_hash = &data[body_end..];
    let actual_hash = sha256(&data[..body_end]);
    if expected_hash != actual_hash {
        return Err(FormatError::new("base pack SHA-256 mismatch"));
    }
    let stream = &data[16..body_end];
    if count > stream.len() / 13 {
        return Err(FormatError::new(
            "base pack record count exceeds payload size",
        ));
    }
    let mut pos = 0usize;
    let mut records = Vec::with_capacity(count);
    for _ in 0..count {
        if pos + 1 + 8 + 4 > stream.len() {
            return Err(FormatError::new("truncated base pack record header"));
        }
        let kind = RecordKind::from_u8(stream[pos])
            .ok_or_else(|| FormatError::new("unknown record kind in base pack"))?;
        pos += 1;
        let key = u64::from_le_bytes(stream[pos..pos + 8].try_into().unwrap());
        pos += 8;
        let len = u32::from_le_bytes(stream[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        if pos + len > stream.len() {
            return Err(FormatError::new("truncated base pack record payload"));
        }
        let payload = stream[pos..pos + len].to_vec();
        pos += len;
        records.push(RawRecord::new(kind, key, payload));
    }
    if pos != stream.len() {
        return Err(FormatError::new("trailing bytes in base pack"));
    }
    let root = root_hash(&records)?;
    let summary = PackSummary {
        root_hash: root,
        file_sha256: actual_hash,
        counts: RecordCounts::from_records(&records),
    };
    Ok((records, summary))
}

pub fn read_base_pack(path: &Path) -> Result<Vec<RawRecord>, FormatError> {
    read_base_pack_files(path).map(|(records, _)| records)
}

pub fn write_manifest(path: &Path, manifest: &Manifest) -> Result<(), FormatError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| FormatError::new(format!("create dir: {e}")))?;
    }
    let text = serde_json::to_string_pretty(manifest)
        .map_err(|e| FormatError::new(format!("serialize manifest: {e}")))?;
    fs::write(path, format!("{text}\n"))
        .map_err(|e| FormatError::new(format!("write manifest: {e}")))
}

pub fn read_manifest(path: &Path) -> Result<Manifest, FormatError> {
    let text =
        fs::read_to_string(path).map_err(|e| FormatError::new(format!("read manifest: {e}")))?;
    let manifest: Manifest = serde_json::from_str(&text)
        .map_err(|e| FormatError::new(format!("parse manifest: {e}")))?;
    if manifest.format_version != FORMAT_VERSION {
        return Err(FormatError::new(format!(
            "manifest format version {} is not supported (expected {FORMAT_VERSION})",
            manifest.format_version
        )));
    }
    Ok(manifest)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeltaOp {
    Put(RawRecord),
    Delete { kind: RecordKind, key: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delta {
    pub source_root: [u8; 32],
    pub target_root: [u8; 32],
    pub ops: Vec<DeltaOp>,
}

pub fn diff_records(old: &[RawRecord], new: &[RawRecord]) -> Result<Delta, FormatError> {
    let mut old_map: BTreeMap<(u8, u64), &RawRecord> = BTreeMap::new();
    let mut new_map: BTreeMap<(u8, u64), &RawRecord> = BTreeMap::new();
    for record in old {
        old_map.insert(record_order(record), record);
    }
    for record in new {
        new_map.insert(record_order(record), record);
    }
    let mut ops = Vec::new();
    for (order, record) in &new_map {
        match old_map.get(order) {
            Some(previous) if previous.payload == record.payload => {}
            _ => ops.push(DeltaOp::Put((*record).clone())),
        }
    }
    for order in old_map.keys() {
        if !new_map.contains_key(order) {
            let kind = RecordKind::from_u8(order.0)
                .ok_or_else(|| FormatError::new("unknown record kind in diff"))?;
            ops.push(DeltaOp::Delete { kind, key: order.1 });
        }
    }
    ops.sort_by_key(|op| match op {
        DeltaOp::Put(record) => (record.kind as u8, record.key, 0u8),
        DeltaOp::Delete { kind, key } => (*kind as u8, *key, 1u8),
    });
    Ok(Delta {
        source_root: root_hash(old)?,
        target_root: root_hash(new)?,
        ops,
    })
}

pub fn compress_zlib(data: &[u8]) -> Result<Vec<u8>, FormatError> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(data)
        .map_err(|e| FormatError::new(format!("zlib compress: {e}")))?;
    encoder
        .finish()
        .map_err(|e| FormatError::new(format!("zlib finish: {e}")))
}

pub fn decompress_zlib(data: &[u8], expected_len: usize) -> Result<Vec<u8>, FormatError> {
    if expected_len > 1_000_000_000 {
        return Err(FormatError::new("zlib expected length is unreasonable"));
    }
    let mut decoder = ZlibDecoder::new(data);
    let mut out = Vec::with_capacity(expected_len.min(16 * 1024 * 1024));
    decoder
        .read_to_end(&mut out)
        .map_err(|e| FormatError::new(format!("zlib decompress: {e}")))?;
    if out.len() != expected_len {
        return Err(FormatError::new(format!(
            "zlib decompressed length {} does not match header {expected_len}",
            out.len()
        )));
    }
    Ok(out)
}

pub fn encode_delta(delta: &Delta) -> Result<Vec<u8>, FormatError> {
    let stream = delta::encode_ops(&delta.ops)?;
    if stream.len() > MAX_DELTA_RAW {
        return Err(FormatError::new("delta op stream is too large"));
    }
    let compressed = pack2::zstd_compress(&stream, DELTA_ZSTD_LEVEL)?;
    let stream_len = u32::try_from(stream.len())
        .map_err(|_| FormatError::new("delta op stream is too large"))?;
    let compressed_len = u32::try_from(compressed.len())
        .map_err(|_| FormatError::new("compressed delta is too large"))?;
    let mut out = Vec::with_capacity(88 + compressed.len());
    out.extend_from_slice(DELTA_MAGIC);
    out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&delta.source_root);
    out.extend_from_slice(&delta.target_root);
    out.push(DELTA_CODEC_ZSTD);
    out.extend_from_slice(&[0u8; 3]);
    out.extend_from_slice(&stream_len.to_le_bytes());
    out.extend_from_slice(&compressed_len.to_le_bytes());
    out.extend_from_slice(&compressed);
    Ok(out)
}

pub fn decode_delta(data: &[u8]) -> Result<Delta, FormatError> {
    if data.len() < 88 {
        return Err(FormatError::new("delta layer is too short"));
    }
    if &data[..8] != DELTA_MAGIC {
        return Err(FormatError::new("bad delta magic"));
    }
    let version = u32::from_le_bytes(data[8..12].try_into().unwrap());
    if version != FORMAT_VERSION {
        return Err(FormatError::new(format!(
            "unsupported delta version {version}"
        )));
    }
    let source_root: [u8; 32] = data[12..44].try_into().unwrap();
    let target_root: [u8; 32] = data[44..76].try_into().unwrap();
    let codec = data[76];
    if codec != DELTA_CODEC_ZLIB && codec != DELTA_CODEC_ZSTD {
        return Err(FormatError::new(format!("unsupported delta codec {codec}")));
    }
    let uncompressed_len = u32::from_le_bytes(data[80..84].try_into().unwrap()) as usize;
    let compressed_len = u32::from_le_bytes(data[84..88].try_into().unwrap()) as usize;
    if data.len() != 88 + compressed_len {
        return Err(FormatError::new("delta layer length mismatch"));
    }
    if codec == DELTA_CODEC_ZSTD {
        if compressed_len == 0 {
            return Err(FormatError::new("delta layer has no compressed payload"));
        }
        let stream = pack2::zstd_decompress_exact(
            &data[88..],
            uncompressed_len as u64,
            MAX_DELTA_RAW,
            "delta layer",
        )?;
        let ops = delta::decode_ops(&stream)?;
        return Ok(Delta {
            source_root,
            target_root,
            ops,
        });
    }
    let stream = decompress_zlib(&data[88..], uncompressed_len)?;
    if stream.len() < 4 {
        return Err(FormatError::new("truncated delta op stream"));
    }
    let count = u32::from_le_bytes(stream[..4].try_into().unwrap()) as usize;
    if count > (stream.len() - 4) / 14 {
        return Err(FormatError::new("delta op count exceeds stream size"));
    }
    let mut pos = 4usize;
    let mut ops = Vec::with_capacity(count);
    for _ in 0..count {
        if pos + 1 + 1 + 8 + 4 > stream.len() {
            return Err(FormatError::new("truncated delta op header"));
        }
        let op = stream[pos];
        pos += 1;
        let kind = RecordKind::from_u8(stream[pos])
            .ok_or_else(|| FormatError::new("unknown record kind in delta"))?;
        pos += 1;
        let key = u64::from_le_bytes(stream[pos..pos + 8].try_into().unwrap());
        pos += 8;
        let len = u32::from_le_bytes(stream[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        if pos + len > stream.len() {
            return Err(FormatError::new("truncated delta op payload"));
        }
        let payload = stream[pos..pos + len].to_vec();
        pos += len;
        match op {
            1 => ops.push(DeltaOp::Put(RawRecord::new(kind, key, payload))),
            2 => {
                if len != 0 {
                    return Err(FormatError::new("delete delta op has non-empty payload"));
                }
                ops.push(DeltaOp::Delete { kind, key });
            }
            _ => return Err(FormatError::new(format!("unknown delta op {op}"))),
        }
    }
    if pos != stream.len() {
        return Err(FormatError::new("trailing bytes in delta op stream"));
    }
    Ok(Delta {
        source_root,
        target_root,
        ops,
    })
}

pub fn write_delta(path: &Path, delta: &Delta) -> Result<(), FormatError> {
    let encoded = encode_delta(delta)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| FormatError::new(format!("create dir: {e}")))?;
    }
    fs::write(path, encoded).map_err(|e| FormatError::new(format!("write delta layer: {e}")))
}

pub fn read_delta(path: &Path) -> Result<Delta, FormatError> {
    let data = fs::read(path).map_err(|e| FormatError::new(format!("read delta layer: {e}")))?;
    decode_delta(&data)
}

pub fn apply_delta(base: &[RawRecord], delta: &Delta) -> Result<Vec<RawRecord>, FormatError> {
    let current_root = root_hash(base)?;
    if current_root != delta.source_root {
        return Err(FormatError::new(format!(
            "delta source root {} does not match base root {}",
            hex(&delta.source_root),
            hex(&current_root)
        )));
    }
    let mut map: BTreeMap<(u8, u64), RawRecord> = BTreeMap::new();
    for record in base {
        map.insert(record_order(record), record.clone());
    }
    for op in &delta.ops {
        match op {
            DeltaOp::Put(record) => {
                map.insert(record_order(record), record.clone());
            }
            DeltaOp::Delete { kind, key } => {
                map.remove(&(*kind as u8, *key));
            }
        }
    }
    let records: Vec<RawRecord> = map.into_values().collect();
    let target_root = root_hash(&records)?;
    if target_root != delta.target_root {
        return Err(FormatError::new(format!(
            "delta target root mismatch: got {}, expected {}",
            hex(&target_root),
            hex(&delta.target_root)
        )));
    }
    Ok(records)
}

/// Validate a target manifest's root, counts, and bucket Merkle roots against `records`.
pub fn verify_manifest_records(
    records: &[RawRecord],
    manifest: &Manifest,
) -> Result<(), FormatError> {
    let mut sorted = records.to_vec();
    sort_records(&mut sorted);
    let root = root_hash(&sorted)?;
    if hex(&root) != manifest.root_hash {
        return Err(FormatError::new(format!(
            "manifest root {} does not match records root {}",
            manifest.root_hash,
            hex(&root)
        )));
    }
    if RecordCounts::from_records(&sorted) != manifest.counts {
        return Err(FormatError::new(
            "manifest record counts do not match records",
        ));
    }
    ensure_bucket_roots_shape(manifest)?;
    let actual = bucket_roots(&sorted);
    for (kind_idx, actual_kind) in actual.iter().enumerate() {
        for (bucket, actual_root) in actual_kind.iter().enumerate() {
            if manifest.bucket_roots[kind_idx][bucket] != *actual_root {
                return Err(FormatError::new(format!(
                    "manifest bucket root mismatch for kind {} bucket {}",
                    kind_idx + 1,
                    bucket
                )));
            }
        }
    }
    Ok(())
}

fn ensure_bucket_roots_shape(manifest: &Manifest) -> Result<(), FormatError> {
    if manifest.bucket_roots.len() != RecordKind::ALL.len() {
        return Err(FormatError::new(format!(
            "manifest has {} record kinds of bucket roots, expected {}",
            manifest.bucket_roots.len(),
            RecordKind::ALL.len()
        )));
    }
    for roots in &manifest.bucket_roots {
        if roots.len() != BUCKET_COUNT {
            return Err(FormatError::new(format!(
                "manifest has {} buckets for a record kind, expected {BUCKET_COUNT}",
                roots.len()
            )));
        }
        for root in roots {
            if root.len() != 64 || unhex(root).is_err() {
                return Err(FormatError::new(
                    "manifest contains an invalid bucket root hex digest",
                ));
            }
        }
    }
    Ok(())
}

/// Buckets whose record set differs between `old` and the target described by `target_manifest`.
/// This is the network sync plan for an unknown old version: only these buckets need digests or
/// records transferred.
pub fn changed_buckets(
    old: &[RawRecord],
    target_manifest: &Manifest,
) -> Result<Vec<(RecordKind, usize)>, FormatError> {
    ensure_bucket_roots_shape(target_manifest)?;
    let mut old_sorted = old.to_vec();
    sort_records(&mut old_sorted);
    let mut changed = Vec::new();
    for (kind_idx, kind) in RecordKind::ALL.iter().enumerate() {
        for (bucket, root) in target_manifest.bucket_roots[kind_idx]
            .iter()
            .enumerate()
            .take(BUCKET_COUNT)
        {
            let actual = hex(&bucket_root(&old_sorted, *kind, bucket));
            if actual != *root {
                changed.push((*kind, bucket));
            }
        }
    }
    Ok(changed)
}

/// Produce a direct delta from arbitrary `old` records to `target`, using only the changed
/// buckets advertised by `target_manifest`. No intermediate version is required: this is the
/// same record-level direct patch as `diff_records(old, target)`, partitioned by bucket Merkle
/// comparison. The result verifies source and target roots on apply.
pub fn bucket_sync_delta(
    old: &[RawRecord],
    target: &[RawRecord],
    target_manifest: &Manifest,
) -> Result<Delta, FormatError> {
    verify_manifest_records(target, target_manifest)?;
    let changed: std::collections::BTreeSet<(u8, usize)> = changed_buckets(old, target_manifest)?
        .into_iter()
        .map(|(kind, bucket)| (kind as u8, bucket))
        .collect();
    let full = diff_records(old, target)?;
    let mut ops = Vec::new();
    for op in full.ops {
        let (kind, key) = match &op {
            DeltaOp::Put(record) => (record.kind, record.key),
            DeltaOp::Delete { kind, key } => (*kind, *key),
        };
        if changed.contains(&(kind as u8, bucket_of(key))) {
            ops.push(op);
        } else {
            return Err(FormatError::new(format!(
                "direct diff touches unchanged bucket kind={} key={}",
                kind as u8, key
            )));
        }
    }
    Ok(Delta {
        source_root: root_hash(old)?,
        target_root: root_hash(target)?,
        ops,
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncStats {
    pub changed_buckets: usize,
    pub compared_entries: usize,
    pub fetched_records: usize,
    pub deleted_records: usize,
    pub fetched_bytes: usize,
}

/// Compare the installed content index (`local_records` / `local_manifest`) against a target
/// manifest and its bucket digest tables. The caller supplies callbacks for the two network-like
/// operations: reading a target bucket's `(key, content_hash)` index, and fetching one target
/// record payload. Only records in differing buckets and with missing/changed content hashes are
/// listed for fetch; only local keys absent from the target bucket are listed for deletion.
pub fn plan_and_build_sync_delta<FDigest, FRecord>(
    local_records: &[RawRecord],
    target_manifest: &Manifest,
    target_bucket_digests: FDigest,
    fetch_record: FRecord,
) -> Result<(Delta, SyncStats), FormatError>
where
    FDigest: FnMut(RecordKind, usize) -> Result<Vec<(u64, [u8; 32])>, FormatError>,
    FRecord: FnMut(RecordKind, u64) -> Result<RawRecord, FormatError>,
{
    ensure_bucket_roots_shape(target_manifest)?;
    let mut local_sorted = local_records.to_vec();
    sort_records(&mut local_sorted);
    let local_root = root_hash(&local_sorted)?;
    let target_root = unhex(&target_manifest.root_hash)?;
    if target_root.len() != 32 {
        return Err(FormatError::new(
            "target manifest root hash is not 32 bytes",
        ));
    }
    let target_root: [u8; 32] = target_root.try_into().unwrap();
    if local_root == target_root {
        // Already at target version; no index or record transfer is needed.
        return Ok((
            Delta {
                source_root: local_root,
                target_root,
                ops: Vec::new(),
            },
            SyncStats::default(),
        ));
    }

    let mut target_bucket_digests = target_bucket_digests;
    let mut fetch_record = fetch_record;
    let mut stats = SyncStats::default();
    let mut ops = Vec::new();
    for (kind_idx, kind) in RecordKind::ALL.iter().enumerate() {
        for (bucket, root) in target_manifest.bucket_roots[kind_idx]
            .iter()
            .enumerate()
            .take(BUCKET_COUNT)
        {
            let local_bucket_hash = hex(&bucket_root(&local_sorted, *kind, bucket));
            if local_bucket_hash == *root {
                continue;
            }
            stats.changed_buckets += 1;
            let target_digests = target_bucket_digests(*kind, bucket)?;
            let local_digests = bucket_digests(&local_sorted, *kind, bucket);
            let local_map: BTreeMap<u64, [u8; 32]> = local_digests.into_iter().collect();
            let mut target_map: BTreeMap<u64, [u8; 32]> = BTreeMap::new();
            for (key, digest) in target_digests {
                target_map.insert(key, digest);
            }
            stats.compared_entries += local_map.len() + target_map.len();
            // Content hashes present in the target and absent or different locally must be fetched.
            for (key, target_hash) in &target_map {
                match local_map.get(key) {
                    Some(local_hash) if local_hash == target_hash => {}
                    _ => {
                        let record = fetch_record(*kind, *key)?;
                        if record.kind != *kind || record.key != *key {
                            return Err(FormatError::new(format!(
                                "fetched record kind/key mismatch for kind={} key={key}",
                                *kind as u8
                            )));
                        }
                        let fetched_hash = sha256(&record.payload);
                        if fetched_hash != *target_hash {
                            return Err(FormatError::new(format!(
                                "fetched record content hash mismatch for kind={} key={key}",
                                *kind as u8
                            )));
                        }
                        stats.fetched_records += 1;
                        stats.fetched_bytes += record.payload.len();
                        ops.push(DeltaOp::Put(record));
                    }
                }
            }
            for key in local_map.keys() {
                if !target_map.contains_key(key) {
                    stats.deleted_records += 1;
                    ops.push(DeltaOp::Delete {
                        kind: *kind,
                        key: *key,
                    });
                }
            }
        }
    }
    ops.sort_by_key(|op| match op {
        DeltaOp::Put(record) => (record.kind as u8, record.key, 0u8),
        DeltaOp::Delete { kind, key } => (*kind as u8, *key, 1u8),
    });
    let delta = Delta {
        source_root: local_root,
        target_root,
        ops,
    };
    let applied = apply_delta(&local_sorted, &delta)?;
    let applied_root = hex(&root_hash(&applied)?);
    if applied_root != target_manifest.root_hash {
        return Err(FormatError::new(format!(
            "sync result root {applied_root} does not match target manifest {}",
            target_manifest.root_hash
        )));
    }
    if RecordCounts::from_records(&applied) != target_manifest.counts {
        return Err(FormatError::new(
            "sync result record counts do not match target manifest",
        ));
    }
    Ok((delta, stats))
}

pub fn apply_delta_layer_files(
    base: &[RawRecord],
    layer_paths: &[std::path::PathBuf],
) -> Result<Vec<RawRecord>, FormatError> {
    let mut records = base.to_vec();
    for path in layer_paths {
        let delta = read_delta(path)?;
        records = apply_delta(&records, &delta)?;
    }
    Ok(records)
}

#[cfg(test)]
mod any_to_any_tests {
    use super::*;
    use crate::model::{EdgeRecord, NameRecord, RecordKind, FLAT_GRADE_INDEX};
    use crate::{road_class, surface, use_type};

    fn name(text: &str) -> RawRecord {
        let record = NameRecord {
            text: text.to_string(),
        };
        let key = content_key(b"name", record.text.as_bytes());
        record.raw(key)
    }

    fn edge(llindex: u32) -> RawRecord {
        EdgeRecord {
            key: 42,
            from: 1,
            to: 2,
            way_id: 7,
            llindex,
            name_key: 0,
            ref_key: 0,
            names: Vec::new(),
            lane_count: 0,
            name_consistency: 0,
            geom_key: 0,
            speed_kph: 30,
            speed_limit_kph: 50,
            length_m: 100,
            grade_index: FLAT_GRADE_INDEX,
            road_class: road_class::RESIDENTIAL,
            use_type: use_type::ROAD,
            surface: surface::PAVED,
            density: 0,
            flags: 0,
            access_forward: 1,
            access_reverse: 1,
            geom_reversed: false,
        }
        .raw()
    }

    #[test]
    fn any_to_any_compact_delta_preserves_llindex() {
        let a = vec![edge(1)];
        let c = vec![edge(u32::MAX)];
        let manifest = manifest("test", "c", "config", "input", &c, "").unwrap();
        let delta = bucket_sync_delta(&a, &c, &manifest).unwrap();
        let decoded = decode_delta(&encode_delta(&delta).unwrap()).unwrap();
        let applied = apply_delta(&a, &decoded).unwrap();
        assert_eq!(applied, c);
        let RecordKind::Edge = applied[0].kind else {
            panic!("expected edge record");
        };
        assert_eq!(
            EdgeRecord::decode(applied[0].key, &applied[0].payload)
                .unwrap()
                .llindex,
            u32::MAX
        );
    }

    #[test]
    fn bucket_sync_is_direct_from_any_old_version() {
        let a = vec![name("alpha"), name("beta")];
        let b = vec![name("alpha"), name("gamma")];
        let c = vec![name("alpha"), name("delta"), name("epsilon")];
        let mut c_sorted = c.clone();
        sort_records(&mut c_sorted);
        let manifest = manifest("test", "c", "config", "input", &c_sorted, "").unwrap();

        let changed = changed_buckets(&a, &manifest).unwrap();
        assert!(!changed.is_empty());

        // Direct A -> C without ever existing B.
        let direct = bucket_sync_delta(&a, &c, &manifest).unwrap();
        let applied = apply_delta(&a, &direct).unwrap();
        assert_eq!(applied, c_sorted);

        // Direct B -> C also works; no chain B -> C via A required.
        let direct_b = bucket_sync_delta(&b, &c, &manifest).unwrap();
        assert_eq!(apply_delta(&b, &direct_b).unwrap(), c_sorted);

        let mut corrupted = manifest.clone();
        corrupted.bucket_roots[0][0] = "0".repeat(64);
        assert!(bucket_sync_delta(&a, &c, &corrupted).is_err());
    }

    #[test]
    fn sync_plan_compares_indexes_and_fetches_only_changed_records() {
        let a = vec![name("alpha"), name("beta"), name("gamma")];
        let c = vec![name("alpha"), name("delta"), name("epsilon")];
        let mut c_sorted = c.clone();
        sort_records(&mut c_sorted);
        let target_manifest = manifest("test", "c", "config", "input", &c_sorted, "").unwrap();
        let mut fetched_keys = Vec::new();
        let mut digest_calls = 0usize;
        let (delta, stats) = plan_and_build_sync_delta(
            &a,
            &target_manifest,
            |kind, bucket| {
                digest_calls += 1;
                Ok(bucket_digests(&c_sorted, kind, bucket))
            },
            |kind, key| {
                fetched_keys.push((kind, key));
                c_sorted
                    .iter()
                    .find(|record| record.kind == kind && record.key == key)
                    .cloned()
                    .ok_or_else(|| crate::FormatError::new("missing target record"))
            },
        )
        .unwrap();
        // Every target record not already present locally is fetched once; unchanged "alpha" is not.
        let alpha_key = content_key(b"name", b"alpha");
        assert!(!fetched_keys.iter().any(|(_, key)| *key == alpha_key));
        assert_eq!(stats.fetched_records, fetched_keys.len());
        assert_eq!(stats.fetched_records, 2); // delta, epsilon
        assert_eq!(stats.deleted_records, 2); // beta, gamma
        assert!(stats.changed_buckets >= 1);
        assert!(digest_calls >= 1 && digest_calls <= stats.changed_buckets);
        assert_eq!(apply_delta(&a, &delta).unwrap(), c_sorted);
        // Delta is a direct old->target delta, usable on any base whose root is source_root.
        assert_eq!(
            delta.target_root,
            unhex(&target_manifest.root_hash).unwrap().as_slice()
        );
    }

    #[test]
    fn changed_buckets_detects_record_type_and_bucket_move() {
        let a = vec![name("one")];
        let extra = name("two");
        let kind = RecordKind::Name;
        let bucket = bucket_of(extra.key);
        // Ensure changed_buckets flags exactly the affected bucket for the extra record.
        let mut target_sorted = a.clone();
        target_sorted.push(extra.clone());
        target_sorted.sort_by_key(record_order);
        let manifest = Manifest {
            format_version: crate::FORMAT_VERSION,
            region: "test".to_string(),
            version: "v".to_string(),
            config_hash: "c".to_string(),
            input_hash: "i".to_string(),
            root_hash: hex(&root_hash(&target_sorted).unwrap()),
            base_sha256: String::new(),
            counts: RecordCounts::from_records(&target_sorted),
            bucket_roots: bucket_roots(&target_sorted),
        };
        let changed = changed_buckets(&a, &manifest).unwrap();
        assert_eq!(changed, vec![(kind, bucket)]);
    }
}
