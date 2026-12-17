//! Vector-tile content digests, tile-set roots, TOC diffs, and `.stdelta` content deltas.
//!
//! Tile keys are the MBTiles coordinates `(zoom_level, tile_column, tile_row)`
//! exactly as stored in SQLite (TMS `tile_row`, no coordinate conversion).
//! A `.stdelta` carries only PUT_PATCH, PUT_NEW, and DELETE operations sorted by
//! tile key. Changed tiles are zstd-compressed with the old tile bytes as a raw
//! dictionary; added tiles are zstd-compressed without a dictionary.

use std::collections::BTreeMap;
use std::io;

use sha2::{Digest, Sha256};
use zstd::bulk::{Compressor, Decompressor};

use crate::{sha256, FormatError};

pub const TILE_DELTA_MAGIC: [u8; 8] = *b"SCTILE01";
pub const TILE_DELTA_VERSION: u32 = 1;
pub const TILE_DELTA_CODEC_ZSTD: u8 = 1;
pub const TILE_PATCH_ZSTD_LEVEL: i32 = 19;
pub const MAX_TILE_UNCOMPRESSED_LEN: usize = 256 * 1024 * 1024;

const TILE_ROOT_MAGIC: [u8; 8] = *b"SCTILES1";
const OP_PUT_PATCH: u8 = 1;
const OP_PUT_NEW: u8 = 2;
const OP_DELETE: u8 = 3;
const HEADER_LEN: usize = 8 + 4 + 1 + 4 + 32 + 32;

/// MBTiles tile coordinates exactly as stored in SQLite.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TileKey {
    pub z: u8,
    pub x: u32,
    pub y: u32,
}

impl TileKey {
    pub const fn new(z: u8, x: u32, y: u32) -> Self {
        Self { z, x, y }
    }
}

pub type TileDigest = [u8; 32];

/// Sorted tile key -> content SHA-256 map; acts as an installed/target TOC.
pub type TileDigestMap = BTreeMap<TileKey, TileDigest>;

pub fn tile_digest(data: &[u8]) -> TileDigest {
    sha256(data)
}

pub fn tile_digest_map<'a, I>(tiles: I) -> TileDigestMap
where
    I: IntoIterator<Item = (TileKey, &'a [u8])>,
{
    tiles
        .into_iter()
        .map(|(key, data)| (key, tile_digest(data)))
        .collect()
}

/// Deterministic root over sorted `(z, x, y, content_sha256)` entries.
pub fn tile_set_root(digests: &TileDigestMap) -> TileDigest {
    let mut hasher = Sha256::new();
    hasher.update(TILE_ROOT_MAGIC);
    hasher.update((digests.len() as u64).to_le_bytes());
    for (key, hash) in digests {
        hasher.update([key.z]);
        hasher.update(key.x.to_le_bytes());
        hasher.update(key.y.to_le_bytes());
        hasher.update(hash);
    }
    hasher.finalize().into()
}

/// Keys whose tile content differs between two TOCs (any installed/target pair).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TileCatalogDiff {
    pub changed: Vec<TileKey>,
    pub added: Vec<TileKey>,
    pub removed: Vec<TileKey>,
    pub unchanged: usize,
}

impl TileCatalogDiff {
    pub fn changed_or_added(&self) -> impl Iterator<Item = TileKey> + '_ {
        self.changed.iter().chain(self.added.iter()).copied()
    }
}

pub fn diff_tile_catalogs(installed: &TileDigestMap, target: &TileDigestMap) -> TileCatalogDiff {
    let mut keys: Vec<TileKey> = installed.keys().chain(target.keys()).copied().collect();
    keys.sort_unstable();
    keys.dedup();

    let mut diff = TileCatalogDiff::default();
    for key in keys {
        match (installed.get(&key), target.get(&key)) {
            (Some(old), Some(new)) if old == new => diff.unchanged += 1,
            (Some(_), Some(_)) => diff.changed.push(key),
            (None, Some(_)) => diff.added.push(key),
            (Some(_), None) => diff.removed.push(key),
            (None, None) => {}
        }
    }
    diff
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedTileDelta {
    pub bytes: Vec<u8>,
    pub source_root: TileDigest,
    pub target_root: TileDigest,
    pub ops: usize,
    pub changed: usize,
    pub added: usize,
    pub removed: usize,
}

/// Encode a tile-content delta from `source` to `target`.
///
/// The closures fetch tile bytes for keys present in each digest map; they are
/// called only for changed/added tiles.
pub fn encode_tile_delta<FO, FN, O, N>(
    source: &TileDigestMap,
    target: &TileDigestMap,
    mut old_tile: FO,
    mut new_tile: FN,
) -> Result<EncodedTileDelta, FormatError>
where
    FO: FnMut(TileKey) -> Result<O, FormatError>,
    O: AsRef<[u8]>,
    FN: FnMut(TileKey) -> Result<N, FormatError>,
    N: AsRef<[u8]>,
{
    let source_root = tile_set_root(source);
    let target_root = tile_set_root(target);

    let mut keys: Vec<TileKey> = source.keys().chain(target.keys()).copied().collect();
    keys.sort_unstable();
    keys.dedup();

    let mut body = Vec::new();
    let mut changed = 0usize;
    let mut added = 0usize;
    let mut removed = 0usize;

    for key in keys {
        match (source.get(&key), target.get(&key)) {
            (Some(old_hash), Some(new_hash)) if old_hash == new_hash => {}
            (Some(old_hash), Some(new_hash)) => {
                let old = old_tile(key)?;
                let old = old.as_ref();
                if tile_digest(old) != *old_hash {
                    return Err(FormatError::new(format!(
                        "source tile {} digest does not match source catalog",
                        key_label(key)
                    )));
                }
                let new = new_tile(key)?;
                let new = new.as_ref();
                if tile_digest(new) != *new_hash {
                    return Err(FormatError::new(format!(
                        "target tile {} digest does not match target catalog",
                        key_label(key)
                    )));
                }
                let new_len = length_u32(new.len(), "uncompressed tile", key)?;
                if new.len() > MAX_TILE_UNCOMPRESSED_LEN {
                    return Err(FormatError::new(format!(
                        "tile {} exceeds maximum tile length",
                        key_label(key)
                    )));
                }
                let mut compressor = Compressor::with_dictionary(TILE_PATCH_ZSTD_LEVEL, old)
                    .map_err(|err| zstd_error("compress", key, err))?;
                let compressed = compressor
                    .compress(new)
                    .map_err(|err| zstd_error("compress", key, err))?;
                let compressed_len = length_u32(compressed.len(), "compressed patch", key)?;

                body.push(OP_PUT_PATCH);
                push_key(&mut body, key);
                body.extend_from_slice(new_hash);
                body.extend_from_slice(&new_len.to_le_bytes());
                body.extend_from_slice(&compressed_len.to_le_bytes());
                body.extend_from_slice(&compressed);
                changed += 1;
            }
            (None, Some(new_hash)) => {
                let new = new_tile(key)?;
                let new = new.as_ref();
                if tile_digest(new) != *new_hash {
                    return Err(FormatError::new(format!(
                        "target tile {} digest does not match target catalog",
                        key_label(key)
                    )));
                }
                let new_len = length_u32(new.len(), "uncompressed tile", key)?;
                if new.len() > MAX_TILE_UNCOMPRESSED_LEN {
                    return Err(FormatError::new(format!(
                        "tile {} exceeds maximum tile length",
                        key_label(key)
                    )));
                }
                let mut compressor = Compressor::new(TILE_PATCH_ZSTD_LEVEL)
                    .map_err(|err| zstd_error("compress", key, err))?;
                let compressed = compressor
                    .compress(new)
                    .map_err(|err| zstd_error("compress", key, err))?;
                let compressed_len = length_u32(compressed.len(), "compressed tile", key)?;

                body.push(OP_PUT_NEW);
                push_key(&mut body, key);
                body.extend_from_slice(new_hash);
                body.extend_from_slice(&new_len.to_le_bytes());
                body.extend_from_slice(&compressed_len.to_le_bytes());
                body.extend_from_slice(&compressed);
                added += 1;
            }
            (Some(_), None) => {
                body.push(OP_DELETE);
                push_key(&mut body, key);
                removed += 1;
            }
            (None, None) => {}
        }
    }

    let ops = changed + added + removed;
    let ops_u32 = u32::try_from(ops)
        .map_err(|_| FormatError::new("tile delta op count does not fit in u32"))?;

    let mut bytes = Vec::with_capacity(HEADER_LEN + body.len());
    bytes.extend_from_slice(&TILE_DELTA_MAGIC);
    bytes.extend_from_slice(&TILE_DELTA_VERSION.to_le_bytes());
    bytes.push(TILE_DELTA_CODEC_ZSTD);
    bytes.extend_from_slice(&ops_u32.to_le_bytes());
    bytes.extend_from_slice(&source_root);
    bytes.extend_from_slice(&target_root);
    bytes.extend_from_slice(&body);

    Ok(EncodedTileDelta {
        bytes,
        source_root,
        target_root,
        ops,
        changed,
        added,
        removed,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TileApplyReport {
    pub ops: u32,
    pub changed: u32,
    pub added: u32,
    pub removed: u32,
    pub source_root: TileDigest,
    pub target_root: TileDigest,
}

/// Apply a `.stdelta` to a source tile set and verify the resulting tile-set root.
///
/// `source_digests` is the caller's installed TOC. `old_tile` fetches source
/// tile bytes (required for PUT_PATCH and DELETE, and called for PUT_NEW as an
/// existence check that must return `None`), `put_tile` writes a new tile
/// payload, and `remove_tile` removes a deleted tile.
pub fn apply_tile_delta<FO, O, FP, FR>(
    delta: &[u8],
    source_digests: &TileDigestMap,
    mut old_tile: FO,
    mut put_tile: FP,
    mut remove_tile: FR,
) -> Result<TileApplyReport, FormatError>
where
    FO: FnMut(TileKey) -> Result<Option<O>, FormatError>,
    O: AsRef<[u8]>,
    FP: FnMut(TileKey, &[u8]) -> Result<(), FormatError>,
    FR: FnMut(TileKey) -> Result<(), FormatError>,
{
    let mut reader = Reader::new(delta);
    let magic = reader.take(8)?;
    if magic != TILE_DELTA_MAGIC.as_slice() {
        return Err(FormatError::new("invalid tile delta magic"));
    }
    let version = reader.u32()?;
    if version != TILE_DELTA_VERSION {
        return Err(FormatError::new(format!(
            "unsupported tile delta version {version}"
        )));
    }
    let codec = reader.u8()?;
    if codec != TILE_DELTA_CODEC_ZSTD {
        return Err(FormatError::new(format!(
            "unsupported tile delta codec {codec}"
        )));
    }
    let op_count = reader.u32()?;
    let source_root = reader.digest()?;
    let target_root = reader.digest()?;

    let actual_source_root = tile_set_root(source_digests);
    if actual_source_root != source_root {
        return Err(FormatError::new(format!(
            "source tile-set root mismatch: delta expects {}, source has {}",
            crate::hex(&source_root),
            crate::hex(&actual_source_root)
        )));
    }

    let mut working = source_digests.clone();
    let mut previous_key: Option<TileKey> = None;
    let mut changed = 0u32;
    let mut added = 0u32;
    let mut removed = 0u32;

    for _ in 0..op_count {
        let tag = reader.u8()?;
        let key = reader.key()?;
        if let Some(previous) = previous_key {
            if key <= previous {
                return Err(FormatError::new(format!(
                    "tile delta ops are not strictly sorted at {}",
                    key_label(key)
                )));
            }
        }
        previous_key = Some(key);

        match tag {
            OP_PUT_PATCH => {
                let new_hash = reader.digest()?;
                let new_len = reader.length()?;
                let compressed_len = reader.length()?;
                if new_len > MAX_TILE_UNCOMPRESSED_LEN {
                    return Err(FormatError::new(format!(
                        "tile {} uncompressed length {} exceeds limit",
                        key_label(key),
                        new_len
                    )));
                }
                if compressed_len > MAX_TILE_UNCOMPRESSED_LEN {
                    return Err(FormatError::new(format!(
                        "tile {} compressed length {} exceeds limit",
                        key_label(key),
                        compressed_len
                    )));
                }
                let compressed = reader.take(compressed_len).map_err(|err| {
                    FormatError::new(format!(
                        "tile {} truncated patch payload: {err}",
                        key_label(key)
                    ))
                })?;

                let expected_source_hash = working.get(&key).copied().ok_or_else(|| {
                    FormatError::new(format!(
                        "PUT_PATCH targets absent source tile {}",
                        key_label(key)
                    ))
                })?;
                let old = old_tile(key)?.ok_or_else(|| {
                    FormatError::new(format!("missing source tile bytes for {}", key_label(key)))
                })?;
                let old = old.as_ref();
                if tile_digest(old) != expected_source_hash {
                    return Err(FormatError::new(format!(
                        "source tile {} hash mismatch",
                        key_label(key)
                    )));
                }

                let mut decompressor = Decompressor::with_dictionary(old)
                    .map_err(|err| zstd_error("decompress", key, err))?;
                let new = decompressor
                    .decompress(compressed, new_len)
                    .map_err(|err| zstd_error("decompress", key, err))?;
                if new.len() != new_len {
                    return Err(FormatError::new(format!(
                        "tile {} decompressed length {} != expected {}",
                        key_label(key),
                        new.len(),
                        new_len
                    )));
                }
                if tile_digest(&new) != new_hash {
                    return Err(FormatError::new(format!(
                        "tile {} new content hash mismatch",
                        key_label(key)
                    )));
                }

                put_tile(key, &new)?;
                working.insert(key, new_hash);
                changed = changed
                    .checked_add(1)
                    .ok_or_else(|| FormatError::new("tile delta changed count overflow"))?;
            }
            OP_PUT_NEW => {
                let new_hash = reader.digest()?;
                let new_len = reader.length()?;
                let compressed_len = reader.length()?;
                if new_len > MAX_TILE_UNCOMPRESSED_LEN {
                    return Err(FormatError::new(format!(
                        "tile {} uncompressed length {} exceeds limit",
                        key_label(key),
                        new_len
                    )));
                }
                if compressed_len > MAX_TILE_UNCOMPRESSED_LEN {
                    return Err(FormatError::new(format!(
                        "tile {} compressed length {} exceeds limit",
                        key_label(key),
                        compressed_len
                    )));
                }
                let compressed = reader.take(compressed_len).map_err(|err| {
                    FormatError::new(format!("tile {} truncated payload: {err}", key_label(key)))
                })?;

                if working.contains_key(&key) {
                    return Err(FormatError::new(format!(
                        "PUT_NEW targets existing tile {}",
                        key_label(key)
                    )));
                }
                if old_tile(key)?.is_some() {
                    return Err(FormatError::new(format!(
                        "PUT_NEW tile {} already exists in source",
                        key_label(key)
                    )));
                }

                let mut decompressor =
                    Decompressor::new().map_err(|err| zstd_error("decompress", key, err))?;
                let new = decompressor
                    .decompress(compressed, new_len)
                    .map_err(|err| zstd_error("decompress", key, err))?;
                if new.len() != new_len {
                    return Err(FormatError::new(format!(
                        "tile {} decompressed length {} != expected {}",
                        key_label(key),
                        new.len(),
                        new_len
                    )));
                }
                if tile_digest(&new) != new_hash {
                    return Err(FormatError::new(format!(
                        "tile {} new content hash mismatch",
                        key_label(key)
                    )));
                }

                put_tile(key, &new)?;
                working.insert(key, new_hash);
                added = added
                    .checked_add(1)
                    .ok_or_else(|| FormatError::new("tile delta added count overflow"))?;
            }
            OP_DELETE => {
                let expected_source_hash = working.get(&key).copied().ok_or_else(|| {
                    FormatError::new(format!(
                        "DELETE targets absent source tile {}",
                        key_label(key)
                    ))
                })?;
                let old = old_tile(key)?.ok_or_else(|| {
                    FormatError::new(format!("missing source tile bytes for {}", key_label(key)))
                })?;
                if tile_digest(old.as_ref()) != expected_source_hash {
                    return Err(FormatError::new(format!(
                        "source tile {} hash mismatch",
                        key_label(key)
                    )));
                }
                remove_tile(key)?;
                working.remove(&key);
                removed = removed
                    .checked_add(1)
                    .ok_or_else(|| FormatError::new("tile delta removed count overflow"))?;
            }
            _ => {
                return Err(FormatError::new(format!(
                    "unknown tile delta op tag {tag} at {}",
                    key_label(key)
                )))
            }
        }
    }

    if reader.remaining() != 0 {
        return Err(FormatError::new(format!(
            "tile delta has {} trailing bytes",
            reader.remaining()
        )));
    }
    let actual_target_root = tile_set_root(&working);
    if actual_target_root != target_root {
        return Err(FormatError::new(format!(
            "target tile-set root mismatch: delta expects {}, result has {}",
            crate::hex(&target_root),
            crate::hex(&actual_target_root)
        )));
    }

    Ok(TileApplyReport {
        ops: op_count,
        changed,
        added,
        removed,
        source_root,
        target_root,
    })
}

fn length_u32(len: usize, what: &str, key: TileKey) -> Result<u32, FormatError> {
    u32::try_from(len).map_err(|_| {
        FormatError::new(format!(
            "{what} length {len} for tile {} does not fit in u32",
            key_label(key)
        ))
    })
}

fn key_label(key: TileKey) -> String {
    format!("({},{},{})", key.z, key.x, key.y)
}

fn zstd_error(action: &str, key: TileKey, err: io::Error) -> FormatError {
    FormatError::new(format!(
        "zstd {action} failed for tile {}: {err}",
        key_label(key)
    ))
}

fn push_key(out: &mut Vec<u8>, key: TileKey) {
    out.push(key.z);
    out.extend_from_slice(&key.x.to_le_bytes());
    out.extend_from_slice(&key.y.to_le_bytes());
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
            .ok_or_else(|| FormatError::new("tile delta length overflow"))?;
        if end > self.data.len() {
            return Err(FormatError::new("truncated tile delta"));
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, FormatError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, FormatError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn length(&mut self) -> Result<usize, FormatError> {
        Ok(self.u32()? as usize)
    }

    fn digest(&mut self) -> Result<TileDigest, FormatError> {
        let bytes = self.take(32)?;
        let mut digest = [0u8; 32];
        digest.copy_from_slice(bytes);
        Ok(digest)
    }

    fn key(&mut self) -> Result<TileKey, FormatError> {
        let z = self.u8()?;
        let x = self.u32()?;
        let y = self.u32()?;
        Ok(TileKey::new(z, x, y))
    }
}
