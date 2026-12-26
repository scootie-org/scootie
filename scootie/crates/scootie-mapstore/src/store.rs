//! Install/update/status/rollback engine for the active map root.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};
use scootie_router_format::geocoder_pack;
use scootie_router_format::pack3::{self, Pack3Chunk};
use scootie_router_format::patch;
use scootie_router_format::row;
use scootie_router_format::scootiemap::{
    self, compare_bucket_roots, compute_chunk_component_root, compute_chunk_component_root_single,
    compute_image_root_from_parts, compute_tile_component_root, encode_geocoder_chunks,
    read_bucket_table_from_bytes, read_index_file, read_index_from_file, read_scootiemap,
    verify_scootiemap, write_index_file, BucketTable, ComponentChunk, ComponentKind, ImageHeader,
    ImageIndex, IndexEntry, BUCKET_COUNT, CODEC_RAW, CODEC_ZSTD, GEOCODER_PACK_SECTION,
    INDEX_FILE_MAGIC,
};
use scootie_router_format::tiles::{tile_digest_map, tile_set_root, TileDigestMap, TileKey};
use scootie_router_format::{
    bucket_of, hex, read_manifest, Manifest, PackSummary, RawRecord, RecordCounts, FORMAT_VERSION,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{MapstoreError, Result};
use crate::mbtiles;
use crate::range::{open_target, read_exact_at, read_range, RangeReader};
use crate::slot::{
    self, activate_slot, cleanup_stage, create_stage_dir, current_slot, gc_old_slots,
    previous_slot, publish_stage, validate_slot, SlotMeta,
};

pub const DEFAULT_ACTIVE_ROOT: &str = "/data/maps/active";

const MAX_HEADER_LEN: u64 = 64 * 1024;
const MIN_HEADER_LEN: u64 = 344;
const MAX_METADATA_LEN: u64 = 64 * 1024 * 1024;
const MAX_TILE_LEN: u64 = 512 * 1024 * 1024;
const MAX_CHUNK_STORED_LEN: u64 = 512 * 1024 * 1024;
const MAX_BUCKET_TABLE_LEN: u64 = 32 * 1024 * 1024;
const MAX_PATCH_LEN: u64 = 1024 * 1024 * 1024;
const PATCH_READ_STEP: u64 = 16 * 1024;
const SLOT_SUMMARY_MAGIC: &[u8; 8] = b"SCSLOT01";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallOutcome {
    pub up_to_date: bool,
    pub region: String,
    pub version: String,
    pub root_hex: String,
    pub slot: String,
    pub previous: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateStage {
    Downloading,
    Applying,
    Verifying,
    Installing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateProgress {
    pub stage: UpdateStage,
    pub fetched_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdateStats {
    pub up_to_date: bool,
    pub target_version: String,
    pub target_root: String,
    pub slot: String,
    pub changed_buckets: usize,
    pub tiles_changed: u64,
    pub tiles_added: u64,
    pub tiles_removed: u64,
    pub tiles_unchanged: u64,
    pub router_chunks_reused: u64,
    pub router_chunks_fetched: u64,
    pub geocoder_chunks_reused: u64,
    pub geocoder_chunks_fetched: u64,
    pub fetched_bytes: u64,
    pub reused_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveStatus {
    pub slot: String,
    pub region: String,
    pub version: String,
    pub root: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RollbackOutcome {
    pub slot: String,
    pub previous_slot: String,
    pub version: String,
    pub root: String,
}

/// A configured map store rooted at the active directory.
#[derive(Clone, Debug)]
pub struct Store {
    root: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SlotGeocoderPack {
    root: String,
    sha256: String,
    index_sha256: String,
    len: u64,
    place_count: u64,
    alias_count: u64,
    street_count: u64,
    house_count: u64,
}

impl SlotGeocoderPack {
    fn from_summary(summary: &geocoder_pack::GeocoderPackSummary) -> Self {
        Self {
            root: hex(&summary.root_hash),
            sha256: hex(&summary.file_sha256),
            index_sha256: hex(&summary.index_sha256),
            len: summary.file_len,
            place_count: summary.counts.place,
            alias_count: summary.counts.alias,
            street_count: summary.counts.street,
            house_count: summary.counts.house,
        }
    }

    fn matches_summary(&self, summary: &geocoder_pack::GeocoderPackSummary) -> Result<()> {
        if self.root != hex(&summary.root_hash)
            || self.sha256 != hex(&summary.file_sha256)
            || self.index_sha256 != hex(&summary.index_sha256)
            || self.len != summary.file_len
            || self.place_count != summary.counts.place
            || self.alias_count != summary.counts.alias
            || self.street_count != summary.counts.street
            || self.house_count != summary.counts.house
        {
            return Err(MapstoreError::new(
                "geocoder.pack does not match recorded pack metadata",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SlotSummary {
    region: String,
    version: String,
    root: String,
    tile_root: String,
    router_root: String,
    geocoder_root: String,
    metadata_sha256: String,
    router_records_root: String,
    router_pack_sha256: String,
    geocoder_bin_len: u64,
    geocoder_bin_sha256: String,
    #[serde(default)]
    geocoder_pack: Option<SlotGeocoderPack>,
    tiles_count: u64,
    router_chunks_count: u64,
    geocoder_chunks_count: u64,
    router_chunk_id: u64,
    router_chunk_section: u8,
    router_chunk_ordinal: u32,
    router_chunk_codec: u8,
    router_counts: RecordCounts,
}

#[allow(clippy::large_enum_variant)] // Loaded once per open slot and held for its lifetime.
enum ActiveIndex {
    Full(ImageIndex),
    Summary(SlotSummary),
}

struct Fetch<'a> {
    reader: &'a dyn RangeReader,
    bytes: u64,
}

impl<'a> Fetch<'a> {
    fn new(reader: &'a dyn RangeReader) -> Self {
        Self { reader, bytes: 0 }
    }

    fn read(&mut self, offset: u64, len: u64, max_len: u64, what: &str) -> Result<Vec<u8>> {
        let bytes = read_range(self.reader, offset, len, max_len, what)?;
        self.bytes += bytes.len() as u64;
        Ok(bytes)
    }
}

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

fn sha256_file(path: &Path) -> Result<[u8; 32]> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        use std::io::Read;
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

// SCRGEO1 pack chunk identity used by SCMAP03 geocoder-pack containers.
fn geocoder_pack_chunk_meta(pack_len: u64, digest: [u8; 32]) -> Result<ComponentChunk> {
    let raw_len = u32::try_from(pack_len)
        .map_err(|_| MapstoreError::new("geocoder pack exceeds u32 length"))?;
    let mut hasher = Sha256::new();
    hasher.update(b"SCMAP03G");
    hasher.update([GEOCODER_PACK_SECTION]);
    hasher.update(digest);
    let hash: [u8; 32] = hasher.finalize().into();
    let id = u64::from_le_bytes(hash[..8].try_into().unwrap());
    Ok(ComponentChunk {
        id: if id == 0 { 1 } else { id },
        bytes: Vec::new(),
        raw_len,
        sha256: digest,
        codec: CODEC_RAW,
        section: GEOCODER_PACK_SECTION,
        ordinal: 0,
    })
}

fn decode_hex32(text: &str) -> Result<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(MapstoreError::new(format!(
            "invalid 32-byte hex digest {text:?}"
        )));
    }
    let mut out = [0u8; 32];
    for (index, slot) in out.iter_mut().enumerate() {
        let byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16)
            .map_err(|_| MapstoreError::new("invalid hex digit in digest"))?;
        *slot = byte;
    }
    Ok(out)
}

fn write_slot_summary(path: &Path, summary: &SlotSummary) -> Result<()> {
    let mut bytes = SLOT_SUMMARY_MAGIC.to_vec();
    bytes.extend(serde_json::to_vec(summary)?);
    write_file_synced(path, &bytes)
}

fn parse_slot_summary(bytes: &[u8]) -> Result<SlotSummary> {
    if !bytes.starts_with(SLOT_SUMMARY_MAGIC) {
        return Err(MapstoreError::new("bad slot index magic"));
    }
    serde_json::from_slice(&bytes[SLOT_SUMMARY_MAGIC.len()..])
        .map_err(|err| MapstoreError::new(format!("parse slot index: {err}")))
}

fn validate_slot_geocoder_pack(
    dir: &Path,
    geocoder_bin: &[u8],
    expected: Option<&SlotGeocoderPack>,
) -> Result<()> {
    let pack_path = dir.join("geocoder.pack");
    match (pack_path.exists(), expected) {
        (true, Some(expected)) => {
            let summary = geocoder_pack::geocoder_pack_summary_file(&pack_path)
                .map_err(|err| MapstoreError::new(format!("read geocoder.pack: {err}")))?;
            expected.matches_summary(&summary)?;
            let matches = geocoder_pack::materialize_smgc_v1_matches_file(&pack_path, geocoder_bin)
                .map_err(|err| MapstoreError::new(format!("materialize geocoder.pack: {err}")))?;
            if !matches {
                return Err(MapstoreError::new(
                    "geocoder.pack does not materialize to slot geocoder.bin",
                ));
            }
        }
        (true, None) => {
            return Err(MapstoreError::new(
                "slot has geocoder.pack without recorded pack metadata",
            ))
        }
        (false, Some(_)) => {
            return Err(MapstoreError::new("slot is missing geocoder.pack"));
        }
        (false, None) => {}
    }
    Ok(())
}

fn read_manifest_geocoder_pack(dir: &Path) -> Result<Option<SlotGeocoderPack>> {
    let text = fs::read_to_string(dir.join("manifest.json"))?;
    let value: serde_json::Value = serde_json::from_str(&text)?;
    match value.get("geocoder_pack") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => serde_json::from_value::<SlotGeocoderPack>(value.clone())
            .map(Some)
            .map_err(|err| MapstoreError::new(format!("parse manifest geocoder_pack: {err}"))),
    }
}

fn is_row_pack(bytes: &[u8]) -> bool {
    bytes.starts_with(row::ROW_PACK_MAGIC)
}

fn decode_router_pack_bytes(bytes: &[u8]) -> Result<(Vec<RawRecord>, PackSummary)> {
    let (records, summary) = if is_row_pack(bytes) {
        row::decode_row_pack(bytes)
            .map_err(|err| MapstoreError::new(format!("decode row pack: {err}")))?
    } else {
        let chunks = pack3::parse_pack3(bytes)
            .map_err(|err| MapstoreError::new(format!("decode router pack: {err}")))?;
        pack3::decode_pack3(&chunks)
            .map_err(|err| MapstoreError::new(format!("decode router pack: {err}")))?
    };
    if canonical_records_root(&records)? != summary.root_hash {
        return Err(MapstoreError::new("router decode root mismatch"));
    }
    Ok((records, summary))
}

fn read_file_range(
    file: &mut File,
    offset: u64,
    len: u64,
    max_len: u64,
    what: &str,
) -> Result<Vec<u8>> {
    if len > max_len {
        return Err(MapstoreError::new(format!("{what} exceeds size limit")));
    }
    let len = usize::try_from(len)
        .map_err(|_| MapstoreError::new(format!("{what} length exceeds usize")))?;
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = vec![0u8; len];
    file.read_exact(&mut bytes)
        .map_err(|err| MapstoreError::new(format!("read {what}: {err}")))?;
    Ok(bytes)
}

fn copy_file_range_with_hash(
    file: &mut File,
    offset: u64,
    len: u64,
    dest: &Path,
) -> Result<[u8; 32]> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    file.seek(SeekFrom::Start(offset))?;
    let dst = File::create(dest)?;
    let mut writer = BufWriter::with_capacity(256 * 1024, dst);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut remaining = len;
    while remaining > 0 {
        let want = usize::try_from(remaining.min(buf.len() as u64)).unwrap();
        file.read_exact(&mut buf[..want])
            .map_err(|err| MapstoreError::new(format!("read container range: {err}")))?;
        writer.write_all(&buf[..want])?;
        hasher.update(&buf[..want]);
        remaining -= want as u64;
    }
    writer.flush()?;
    drop(writer);
    Ok(hasher.finalize().into())
}

fn write_file(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = File::create(path)?;
    file.write_all(data)?;
    Ok(())
}

fn write_file_synced(path: &Path, data: &[u8]) -> Result<()> {
    write_file(path, data)?;
    File::open(path)?.sync_all()?;
    Ok(())
}

struct BackgroundSync {
    handles: Vec<std::thread::JoinHandle<std::io::Result<()>>>,
}

impl BackgroundSync {
    fn new() -> Self {
        Self {
            handles: Vec::new(),
        }
    }

    fn start(&mut self, path: &Path) {
        let path = path.to_path_buf();
        self.handles
            .push(std::thread::spawn(move || File::open(path)?.sync_all()));
    }

    fn join(&mut self) -> Result<()> {
        let mut first_err = None;
        for handle in self.handles.drain(..) {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    if first_err.is_none() {
                        first_err = Some(err.into());
                    }
                }
                Err(_) => {
                    if first_err.is_none() {
                        first_err = Some(MapstoreError::new("map sync thread panicked"));
                    }
                }
            }
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

impl Drop for BackgroundSync {
    fn drop(&mut self) {
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

fn metadata_field<'a>(metadata: &'a serde_json::Value, names: &[&str]) -> Option<&'a str> {
    for name in names {
        if let Some(value) = metadata.get(*name).and_then(|v| v.as_str()) {
            if !value.is_empty() {
                return Some(value);
            }
        }
        if let Some(value) = metadata
            .get("router")
            .and_then(|r| r.get(*name))
            .and_then(|v| v.as_str())
        {
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn write_slot_manifest(
    slot_dir: &Path,
    region: &str,
    version: &str,
    root: &[u8; 32],
    tile_root: &[u8; 32],
    router_root: &[u8; 32],
    geocoder_root: &[u8; 32],
    metadata: &[u8],
    geocoder_pack: Option<&SlotGeocoderPack>,
) -> Result<()> {
    let mut object = match serde_json::from_slice::<serde_json::Value>(metadata) {
        Ok(serde_json::Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };
    object.insert(
        "region".to_string(),
        serde_json::Value::String(region.to_string()),
    );
    object.insert(
        "version".to_string(),
        serde_json::Value::String(version.to_string()),
    );
    object.insert("root".to_string(), serde_json::Value::String(hex(root)));
    object.insert(
        "image_root".to_string(),
        serde_json::Value::String(hex(root)),
    );
    object.insert(
        "tile_root".to_string(),
        serde_json::Value::String(hex(tile_root)),
    );
    object.insert(
        "router_root".to_string(),
        serde_json::Value::String(hex(router_root)),
    );
    object.insert(
        "geocoder_root".to_string(),
        serde_json::Value::String(hex(geocoder_root)),
    );
    match geocoder_pack {
        Some(pack) => {
            object.insert("geocoder_pack".to_string(), serde_json::to_value(pack)?);
        }
        None => {
            object.remove("geocoder_pack");
        }
    }
    if !metadata.is_empty() && serde_json::from_slice::<serde_json::Value>(metadata).is_err() {
        object.insert(
            "metadata".to_string(),
            serde_json::Value::String(String::from_utf8_lossy(metadata).into_owned()),
        );
    }
    let text = serde_json::to_string_pretty(&serde_json::Value::Object(object))? + "\n";
    write_file_synced(&slot_dir.join("manifest.json"), text.as_bytes())
}

#[derive(Clone, Copy, Debug)]
struct ContainerChunk {
    id: u64,
    section: u8,
    ordinal: u32,
    data_offset: u64,
    data_len: u64,
    raw_len: u32,
    codec: u8,
    sha256: [u8; 32],
}

fn single_container_chunk(
    index: &ImageIndex,
    component: ComponentKind,
) -> Result<Option<ContainerChunk>> {
    let mut found: Option<ContainerChunk> = None;
    for table in &index.buckets[component.index()] {
        for entry in &table.entries {
            let IndexEntry::Chunk {
                id,
                section,
                ordinal,
                data_offset,
                data_len,
                raw_len,
                codec,
                sha256,
            } = entry
            else {
                return Ok(None);
            };
            if found.is_some() {
                return Ok(None);
            }
            found = Some(ContainerChunk {
                id: *id,
                section: *section,
                ordinal: *ordinal,
                data_offset: *data_offset,
                data_len: *data_len,
                raw_len: *raw_len,
                codec: *codec,
                sha256: *sha256,
            });
        }
    }
    Ok(found)
}

fn fast_raw_chunks(
    file: &mut File,
    index: &ImageIndex,
    header: &ImageHeader,
) -> Result<Option<(ContainerChunk, ContainerChunk)>> {
    if header.router_chunks_count != 1 || header.geocoder_chunks_count != 1 {
        return Ok(None);
    }
    let Some(router) = single_container_chunk(index, ComponentKind::Router)? else {
        return Ok(None);
    };
    let Some(geocoder) = single_container_chunk(index, ComponentKind::Geocoder)? else {
        return Ok(None);
    };
    if router.codec != CODEC_RAW || geocoder.codec != CODEC_RAW {
        return Ok(None);
    }
    let router_magic = read_file_range(file, router.data_offset, 8, 8, "router magic")?;
    if router_magic != *row::ROW_PACK_MAGIC {
        return Ok(None);
    }
    let geocoder_magic = read_file_range(file, geocoder.data_offset, 8, 8, "geocoder magic")?;
    if geocoder_magic != *geocoder_pack::GEOCODER_PACK_MAGIC {
        return Ok(None);
    }
    Ok(Some((router, geocoder)))
}

fn materialize_fast_install(
    file: &mut File,
    index: &ImageIndex,
    header: &ImageHeader,
    metadata: &[u8],
    stage: &Path,
    router: ContainerChunk,
    geocoder: ContainerChunk,
) -> Result<()> {
    let mut tiles = Vec::with_capacity(header.tiles_count as usize);
    for table in &index.buckets[ComponentKind::Tiles.index()] {
        for entry in &table.entries {
            let IndexEntry::Tile {
                key,
                data_offset,
                data_len,
                sha256: _,
            } = entry
            else {
                return Err(MapstoreError::new("non-tile entry in tile bucket"));
            };
            let bytes = read_file_range(file, *data_offset, *data_len, MAX_TILE_LEN, "tile")?;
            tiles.push((*key, bytes));
        }
    }
    if tiles.len() as u64 != header.tiles_count {
        return Err(MapstoreError::new("tile count mismatch"));
    }
    tiles.sort_by_key(|(key, _)| *key);
    let metadata_rows = mbtiles::metadata_rows(metadata);
    mbtiles::write_mbtiles(
        &stage.join("map.mbtiles"),
        tiles.iter().map(|(key, bytes)| (*key, bytes.as_slice())),
        &metadata_rows,
    )?;
    drop(tiles);

    let router_path = stage.join("router/base.pack");
    if let Some(parent) = router_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let router_header_bytes = read_file_range(
        file,
        router.data_offset,
        row::ROW_PACK_HEADER_LEN as u64,
        row::ROW_PACK_HEADER_LEN as u64,
        "router row pack header",
    )?;
    let router_header = row::parse_row_pack_header(&router_header_bytes)
        .map_err(|err| MapstoreError::new(format!("read router row pack header: {err}")))?;
    let router_sha =
        copy_file_range_with_hash(file, router.data_offset, router.data_len, &router_path)?;
    File::open(&router_path)?.sync_all()?;
    if router.raw_len as u64 != router.data_len || router_sha != router.sha256 {
        return Err(MapstoreError::new(
            "router row pack chunk metadata mismatch",
        ));
    }
    let router_component_root = compute_chunk_component_root_single(
        ComponentKind::Router,
        router.id,
        router.data_len,
        router.raw_len,
        router.codec,
        router.section,
        router.ordinal,
        router.sha256,
    )?;
    if router_component_root != header.router_root {
        return Err(MapstoreError::new(
            "router row pack component root mismatch",
        ));
    }
    let router_summary = PackSummary {
        root_hash: router_header.root_hash,
        file_sha256: router_sha,
        counts: router_header.counts.clone(),
    };
    // Slot record-bucket roots are not consumed by the router or update path;
    // avoid decoding every row only to populate them during install.
    let router_bucket_roots = vec![vec!["0".repeat(64); 64]; 6];
    write_router_manifest_with_buckets(
        stage,
        &header.region,
        &header.version,
        metadata,
        router_bucket_roots,
        &router_summary,
    )?;

    let geocoder_pack_path = stage.join("geocoder.pack");
    let geocoder_pack_sha = copy_file_range_with_hash(
        file,
        geocoder.data_offset,
        geocoder.data_len,
        &geocoder_pack_path,
    )?;
    File::open(&geocoder_pack_path)?.sync_all()?;
    if geocoder.raw_len as u64 != geocoder.data_len || geocoder_pack_sha != geocoder.sha256 {
        return Err(MapstoreError::new("geocoder pack chunk metadata mismatch"));
    }
    let geocoder_component_root = compute_chunk_component_root_single(
        ComponentKind::Geocoder,
        geocoder.id,
        geocoder.data_len,
        geocoder.raw_len,
        geocoder.codec,
        geocoder.section,
        geocoder.ordinal,
        geocoder.sha256,
    )?;
    if geocoder_component_root != header.geocoder_root {
        return Err(MapstoreError::new("geocoder pack component root mismatch"));
    }
    let pack_header_bytes = read_file_range(
        file,
        geocoder.data_offset,
        geocoder_pack::GEOCODER_PACK_HEADER_LEN as u64,
        geocoder_pack::GEOCODER_PACK_HEADER_LEN as u64,
        "geocoder pack header",
    )?;
    let pack_header = geocoder_pack::parse_geocoder_pack_header(&pack_header_bytes)
        .map_err(|err| MapstoreError::new(format!("read geocoder pack header: {err}")))?;
    let pack_len = pack_header
        .rows_offset
        .checked_add(pack_header.rows_len)
        .ok_or_else(|| MapstoreError::new("geocoder pack length overflow"))?;
    if pack_len != geocoder.data_len {
        return Err(MapstoreError::new(
            "container geocoder pack length mismatch",
        ));
    }
    let pack_summary = geocoder_pack::GeocoderPackSummary {
        file_len: pack_len,
        root_hash: pack_header.root_hash,
        file_sha256: geocoder_pack_sha,
        index_sha256: pack_header.index_sha256,
        counts: geocoder_pack::GeocoderRecordCounts {
            place: pack_header.place_count,
            alias: pack_header.alias_count,
            street: pack_header.street_count,
            house: pack_header.house_count,
        },
        smgc_flags: pack_header.smgc_flags,
        smgc_reserved: pack_header.smgc_reserved,
    };
    let geocoder_pack_info = SlotGeocoderPack::from_summary(&pack_summary);
    let geocoder_bin_path = stage.join("geocoder.bin");
    let geocoder_bin_len = geocoder_pack::materialize_smgc_v1_pack_file_to_file_fast(
        &geocoder_pack_path,
        &geocoder_bin_path,
    )
    .map_err(|err| MapstoreError::new(format!("materialize geocoder pack: {err}")))?;
    File::open(&geocoder_bin_path)?.sync_all()?;
    if geocoder_bin_len != header.geocoder_bin_len {
        return Err(MapstoreError::new(
            "materialized geocoder.bin does not match header",
        ));
    }
    if !metadata.is_empty() {
        write_file_synced(&stage.join("metadata.bin"), metadata)?;
    }
    write_slot_manifest(
        stage,
        &header.region,
        &header.version,
        &header.index_root,
        &header.tile_root,
        &header.router_root,
        &header.geocoder_root,
        metadata,
        Some(&geocoder_pack_info),
    )?;
    write_index_file(&stage.join("index.bin"), index)
        .map_err(|err| MapstoreError::new(format!("write index.bin: {err}")))?;
    File::open(stage.join("index.bin"))?.sync_all()?;
    Ok(())
}

fn canonical_records_root(records: &[RawRecord]) -> Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    let mut previous: Option<(u8, u64)> = None;
    for record in records {
        let order = (record.kind as u8, record.key);
        if let Some(prev) = previous {
            if order <= prev {
                return Err(MapstoreError::new(
                    "router records are not sorted with unique keys",
                ));
            }
        }
        previous = Some(order);
        hasher.update([record.kind as u8]);
        hasher.update(record.key.to_le_bytes());
        let len = u32::try_from(record.payload.len())
            .map_err(|_| MapstoreError::new("router record payload exceeds u32"))?;
        hasher.update(len.to_le_bytes());
        hasher.update(&record.payload);
    }
    Ok(hasher.finalize().into())
}

fn compute_bucket_roots(records: &[RawRecord]) -> Vec<Vec<String>> {
    let mut hashers: Box<[[Sha256; 64]; 6]> = Box::new(std::array::from_fn(|_| {
        std::array::from_fn(|_| Sha256::new())
    }));
    for record in records {
        let kind = record.kind.index();
        let bucket = bucket_of(record.key);
        let hasher = &mut hashers[kind][bucket];
        hasher.update(record.key.to_le_bytes());
        hasher.update(sha256_bytes(&record.payload));
    }
    hashers
        .iter_mut()
        .map(|kind_hashers| {
            kind_hashers
                .iter_mut()
                .map(|hasher| hex(&std::mem::replace(hasher, Sha256::new()).finalize()))
                .collect()
        })
        .collect()
}

fn write_router_manifest_fields(
    slot_dir: &Path,
    region: &str,
    version: &str,
    metadata: &[u8],
    bucket_roots: Vec<Vec<String>>,
    summary: &PackSummary,
) -> Result<()> {
    let metadata_json: serde_json::Value =
        serde_json::from_slice(metadata).unwrap_or(serde_json::Value::Null);
    let config_hash =
        metadata_field(&metadata_json, &["router_config_hash", "config_hash"]).unwrap_or("");
    let input_hash =
        metadata_field(&metadata_json, &["router_input_hash", "input_hash"]).unwrap_or("");
    let manifest = Manifest {
        format_version: FORMAT_VERSION,
        region: region.to_string(),
        version: version.to_string(),
        config_hash: config_hash.to_string(),
        input_hash: input_hash.to_string(),
        root_hash: hex(&summary.root_hash),
        base_sha256: hex(&summary.file_sha256),
        counts: summary.counts.clone(),
        bucket_roots,
    };
    scootie_router_format::write_manifest(&slot_dir.join("router/manifest.json"), &manifest)?;
    File::open(slot_dir.join("router/manifest.json"))?.sync_all()?;
    Ok(())
}

fn write_router_manifest(
    slot_dir: &Path,
    region: &str,
    version: &str,
    metadata: &[u8],
    records: &[RawRecord],
    summary: &PackSummary,
) -> Result<()> {
    if canonical_records_root(records)? != summary.root_hash {
        return Err(MapstoreError::new("router decode root mismatch"));
    }
    write_router_manifest_fields(
        slot_dir,
        region,
        version,
        metadata,
        compute_bucket_roots(records),
        summary,
    )
}

fn write_router_manifest_with_buckets(
    slot_dir: &Path,
    region: &str,
    version: &str,
    metadata: &[u8],
    bucket_roots: Vec<Vec<String>>,
    summary: &PackSummary,
) -> Result<()> {
    write_router_manifest_fields(slot_dir, region, version, metadata, bucket_roots, summary)
}

fn header_from_reader(fetch: &mut Fetch<'_>, prefix: &[u8; 32]) -> Result<ImageHeader> {
    let len = fetch.reader.len();
    if len < MIN_HEADER_LEN {
        return Err(MapstoreError::new(format!(
            "target is too short for a scootiemap header ({len} bytes)"
        )));
    }
    if &prefix[..8] != scootiemap::SCOOTIEMAP_MAGIC {
        return Err(MapstoreError::new("bad scootiemap magic"));
    }
    let file_len = u64::from_le_bytes(prefix[16..24].try_into().unwrap());
    if file_len != len {
        return Err(MapstoreError::new(format!(
            "target header file_len {file_len} does not match source length {len}"
        )));
    }
    let header_len = u64::from_le_bytes(prefix[24..32].try_into().unwrap());
    if !(MIN_HEADER_LEN..=MAX_HEADER_LEN).contains(&header_len) || header_len > len {
        return Err(MapstoreError::new(format!(
            "target header_len {header_len} out of bounds"
        )));
    }
    let mut bytes = vec![0u8; header_len as usize];
    bytes[..32].copy_from_slice(prefix);
    if header_len > 32 {
        let rest = fetch.read(32, header_len - 32, MAX_HEADER_LEN, "header")?;
        bytes[32..].copy_from_slice(&rest);
    }
    let header = scootiemap::read_header_from_bytes(&bytes)?;
    if header.file_len != len {
        return Err(MapstoreError::new("header file_len mismatch"));
    }
    Ok(header)
}

/// Recompute target absolute data offsets for unchanged bucket tables whose
/// roots matched but whose payload positions moved, then return the complete
/// target [`ImageIndex`].
fn build_target_index(
    header: ImageHeader,
    mut buckets: [Vec<BucketTable>; scootiemap::COMPONENT_COUNT],
) -> Result<ImageIndex> {
    for component in ComponentKind::ALL {
        for (bucket, table) in buckets[component.index()].iter().enumerate() {
            if table.component != component || table.bucket != bucket {
                return Err(MapstoreError::new(
                    "target bucket table component/bucket mismatch",
                ));
            }
            let desc = &header.buckets[component.index()][bucket];
            if table.root != desc.root {
                return Err(MapstoreError::new(format!(
                    "target {} bucket {bucket} root mismatch",
                    component.name()
                )));
            }
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    enum OrderKey {
        Tile(TileKey),
        Router(u64),
        Geocoder(u8, u32),
    }

    let expected_counts = [
        header.tiles_count,
        header.router_chunks_count,
        header.geocoder_chunks_count,
    ];

    for component in ComponentKind::ALL {
        let (section_offset, section_len) = header.component_data_range(component);
        let mut order: Vec<(OrderKey, usize, usize)> = Vec::new();
        for (bucket_index, table) in buckets[component.index()].iter().enumerate() {
            for (entry_index, entry) in table.entries.iter().enumerate() {
                match (component, entry) {
                    (ComponentKind::Tiles, IndexEntry::Tile { key, .. }) => {
                        order.push((OrderKey::Tile(*key), bucket_index, entry_index));
                    }
                    (ComponentKind::Router, IndexEntry::Chunk { id, section, .. }) => {
                        if !matches!(*section, 1..=6) {
                            return Err(MapstoreError::new(
                                "router chunk entry has invalid section",
                            ));
                        }
                        order.push((OrderKey::Router(*id), bucket_index, entry_index));
                    }
                    (
                        ComponentKind::Geocoder,
                        IndexEntry::Chunk {
                            section, ordinal, ..
                        },
                    ) => {
                        order.push((
                            OrderKey::Geocoder(*section, *ordinal),
                            bucket_index,
                            entry_index,
                        ));
                    }
                    _ => {
                        return Err(MapstoreError::new(
                            "bucket entry kind does not match component",
                        ))
                    }
                }
            }
        }
        if order.len() as u64 != expected_counts[component.index()] {
            return Err(MapstoreError::new(format!(
                "target {} entry count {} does not match header {}",
                component.name(),
                order.len(),
                expected_counts[component.index()]
            )));
        }
        order.sort_by_key(|(key, _, _)| *key);
        for pair in order.windows(2) {
            if pair[0].0 == pair[1].0 {
                return Err(MapstoreError::new(format!(
                    "target {} has duplicate content keys",
                    component.name()
                )));
            }
        }
        let mut cursor = section_offset;
        for (_, bucket_index, entry_index) in order {
            let entry = &mut buckets[component.index()][bucket_index].entries[entry_index];
            match entry {
                IndexEntry::Tile { data_offset, .. } | IndexEntry::Chunk { data_offset, .. } => {
                    *data_offset = cursor;
                }
            }
            cursor = cursor
                .checked_add(entry.data_len())
                .ok_or_else(|| MapstoreError::new("target section offset overflow"))?;
        }
        let section_end = section_offset
            .checked_add(section_len)
            .ok_or_else(|| MapstoreError::new("target section range overflow"))?;
        if cursor != section_end {
            return Err(MapstoreError::new(format!(
                "target {} layout does not fill its section (cursor {cursor}, end {section_end})",
                component.name()
            )));
        }
    }
    Ok(ImageIndex { header, buckets })
}

fn target_tile_digests(index: &ImageIndex) -> Result<TileDigestMap> {
    let mut map = BTreeMap::new();
    for table in &index.buckets[ComponentKind::Tiles.index()] {
        for entry in &table.entries {
            let IndexEntry::Tile { key, sha256, .. } = entry else {
                return Err(MapstoreError::new("non-tile entry in tile bucket"));
            };
            if map.insert(*key, *sha256).is_some() {
                return Err(MapstoreError::new("duplicate tile key in target index"));
            }
        }
    }
    Ok(map)
}

fn local_tile_digests(index: &ImageIndex) -> Result<TileDigestMap> {
    target_tile_digests(index)
}

struct TargetTileEntry {
    key: TileKey,
    data_offset: u64,
    data_len: u64,
    sha256: [u8; 32],
}

fn tile_entries(index: &ImageIndex) -> Result<Vec<TargetTileEntry>> {
    let mut entries = Vec::new();
    for table in &index.buckets[ComponentKind::Tiles.index()] {
        for entry in &table.entries {
            let IndexEntry::Tile {
                key,
                data_offset,
                data_len,
                sha256,
            } = entry
            else {
                return Err(MapstoreError::new("non-tile entry in tile bucket"));
            };
            entries.push(TargetTileEntry {
                key: *key,
                data_offset: *data_offset,
                data_len: *data_len,
                sha256: *sha256,
            });
        }
    }
    entries.sort_by_key(|entry| entry.key);
    Ok(entries)
}

#[derive(Clone, Debug)]
struct TargetChunkEntry {
    id: u64,
    section: u8,
    ordinal: u32,
    data_offset: u64,
    data_len: u64,
    raw_len: u32,
    codec: u8,
    sha256: [u8; 32],
}

fn chunk_entries(index: &ImageIndex, component: ComponentKind) -> Result<Vec<TargetChunkEntry>> {
    let mut out = Vec::new();
    for table in &index.buckets[component.index()] {
        for entry in &table.entries {
            let IndexEntry::Chunk {
                id,
                section,
                ordinal,
                data_offset,
                data_len,
                raw_len,
                codec,
                sha256,
            } = entry
            else {
                return Err(MapstoreError::new(format!(
                    "non-chunk entry in {} bucket",
                    component.name()
                )));
            };
            out.push(TargetChunkEntry {
                id: *id,
                section: *section,
                ordinal: *ordinal,
                data_offset: *data_offset,
                data_len: *data_len,
                raw_len: *raw_len,
                codec: *codec,
                sha256: *sha256,
            });
        }
    }
    match component {
        ComponentKind::Router => out.sort_by_key(|entry| entry.id),
        ComponentKind::Geocoder => out.sort_by_key(|entry| (entry.section, entry.ordinal)),
        ComponentKind::Tiles => {}
    }
    Ok(out)
}

fn load_active_index(active_dir: &Path, meta: &SlotMeta) -> Result<ActiveIndex> {
    let index_path = active_dir.join("index.bin");
    let bytes = fs::read(&index_path)?;
    if bytes.starts_with(INDEX_FILE_MAGIC) {
        let index = read_index_file(&index_path)
            .map_err(|err| MapstoreError::new(format!("read active index.bin: {err}")))?;
        if hex(&index.header.index_root) != meta.root {
            return Err(MapstoreError::new(format!(
                "active index root {} does not match manifest root {}",
                hex(&index.header.index_root),
                meta.root
            )));
        }
        if index.header.region != meta.region || index.header.version != meta.version {
            return Err(MapstoreError::new(
                "active index region/version does not match manifest",
            ));
        }
        Ok(ActiveIndex::Full(index))
    } else if bytes.starts_with(SLOT_SUMMARY_MAGIC) {
        let summary = parse_slot_summary(&bytes)?;
        if summary.root != meta.root
            || summary.region != meta.region
            || summary.version != meta.version
        {
            return Err(MapstoreError::new(
                "active slot index does not match manifest",
            ));
        }
        Ok(ActiveIndex::Summary(summary))
    } else {
        Err(MapstoreError::new("invalid active index.bin magic"))
    }
}

fn report_apply_progress(progress: &mut dyn FnMut(&UpdateProgress), pct: u64) {
    progress(&UpdateProgress {
        stage: UpdateStage::Applying,
        fetched_bytes: pct.min(99),
        total_bytes: 100,
    });
}

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn active_dir(&self) -> PathBuf {
        self.root.join("current")
    }

    pub fn verify_container(path: &Path) -> Result<scootiemap::ImageSummary> {
        verify_scootiemap(path)
            .map_err(|err| MapstoreError::new(format!("verify {}: {err}", path.display())))
    }

    pub fn status(&self) -> Result<Option<ActiveStatus>> {
        let Some(slot) = current_slot(&self.root) else {
            return Ok(None);
        };
        let meta = validate_slot(&self.root, &slot)?;
        Ok(Some(ActiveStatus {
            slot: slot.clone(),
            region: meta.region,
            version: meta.version,
            root: meta.root,
        }))
    }

    pub fn rollback(&self) -> Result<RollbackOutcome> {
        let previous = previous_slot(&self.root)
            .ok_or_else(|| MapstoreError::new("no previous slot available for rollback"))?;
        let target_meta = self.validate_slot_full(&previous)?;
        let (slot, previous_slot) = slot::rollback_slot(&self.root)?;
        if let Err(err) = gc_old_slots(&self.root) {
            log::warn!("mapstore GC failed after rollback: {err}");
        }
        Ok(RollbackOutcome {
            slot,
            previous_slot,
            version: target_meta.version,
            root: target_meta.root,
        })
    }

    fn validate_slot_full(&self, slot: &str) -> Result<SlotMeta> {
        let meta = validate_slot(&self.root, slot)?;
        let dir = self.root.join(slot);
        let index_path = dir.join("index.bin");
        let index_bytes = fs::read(&index_path)?;
        if index_bytes.starts_with(INDEX_FILE_MAGIC) {
            let index = read_index_file(&index_path)
                .map_err(|err| MapstoreError::new(format!("slot {slot} index.bin: {err}")))?;
            if hex(&index.header.index_root) != meta.root
                || index.header.region != meta.region
                || index.header.version != meta.version
            {
                return Err(MapstoreError::new(format!(
                    "slot {slot} index header does not match manifest"
                )));
            }
            let expected_tiles = target_tile_digests(&index)?;
            let expected_tile_root = tile_set_root(&expected_tiles);
            let (digests, tile_root, _) = mbtiles::verify_tiles(&dir.join("map.mbtiles"))?;
            if digests.len() as u64 != index.header.tiles_count || tile_root != expected_tile_root {
                return Err(MapstoreError::new(format!(
                    "slot {slot} map.mbtiles does not match its index"
                )));
            }
            let tile_entries: Vec<(TileKey, [u8; 32])> = digests
                .iter()
                .map(|(key, digest)| (*key, *digest))
                .collect();
            if compute_tile_component_root(&tile_entries)? != index.header.tile_root {
                return Err(MapstoreError::new(format!(
                    "slot {slot} tile component root does not match its index"
                )));
            }
            let geocoder = fs::read(dir.join("geocoder.bin"))?;
            if geocoder.len() as u64 != index.header.geocoder_bin_len
                || sha256_bytes(&geocoder) != index.header.geocoder_bin_sha256
            {
                return Err(MapstoreError::new(format!(
                    "slot {slot} geocoder.bin does not match its index"
                )));
            }
            let manifest_pack = read_manifest_geocoder_pack(&dir)?;
            validate_slot_geocoder_pack(&dir, &geocoder, manifest_pack.as_ref())?;
            let router_summary = read_router_pack(&dir.join("router/base.pack"))?;
            let router_manifest = read_manifest(&dir.join("router/manifest.json"))
                .map_err(|err| MapstoreError::new(format!("read slot router manifest: {err}")))?;
            if router_manifest.root_hash != hex(&router_summary.root_hash)
                || router_manifest.counts != router_summary.counts
                || (!router_manifest.base_sha256.is_empty()
                    && router_manifest.base_sha256 != hex(&router_summary.file_sha256))
            {
                return Err(MapstoreError::new(format!(
                    "slot {slot} router pack does not match router manifest"
                )));
            }
        } else if index_bytes.starts_with(SLOT_SUMMARY_MAGIC) {
            let summary = parse_slot_summary(&index_bytes)?;
            if summary.root != meta.root
                || summary.region != meta.region
                || summary.version != meta.version
            {
                return Err(MapstoreError::new(format!(
                    "slot {slot} index summary does not match manifest"
                )));
            }
            let (digests, _, _) = mbtiles::verify_tiles(&dir.join("map.mbtiles"))?;
            if digests.len() as u64 != summary.tiles_count {
                return Err(MapstoreError::new(format!(
                    "slot {slot} map.mbtiles count does not match its index"
                )));
            }
            let tile_entries: Vec<(TileKey, [u8; 32])> = digests
                .iter()
                .map(|(key, digest)| (*key, *digest))
                .collect();
            let tile_root = compute_tile_component_root(&tile_entries)?;
            if tile_root != decode_hex32(&summary.tile_root)? {
                return Err(MapstoreError::new(format!(
                    "slot {slot} map.mbtiles tile root does not match its index"
                )));
            }
            let geocoder = fs::read(dir.join("geocoder.bin"))?;
            if geocoder.len() as u64 != summary.geocoder_bin_len
                || sha256_bytes(&geocoder) != decode_hex32(&summary.geocoder_bin_sha256)?
            {
                return Err(MapstoreError::new(format!(
                    "slot {slot} geocoder.bin does not match its index"
                )));
            }
            let geocoder_root = decode_hex32(&summary.geocoder_root)?;
            let pack_geocoder_ok = if let Some(pack_meta) = summary.geocoder_pack.as_ref() {
                if summary.geocoder_chunks_count == 1 {
                    let pack_sha = decode_hex32(&pack_meta.sha256)?;
                    let meta = geocoder_pack_chunk_meta(pack_meta.len, pack_sha)?;
                    compute_chunk_component_root_single(
                        ComponentKind::Geocoder,
                        meta.id,
                        pack_meta.len,
                        meta.raw_len,
                        meta.codec,
                        meta.section,
                        meta.ordinal,
                        meta.sha256,
                    )? == geocoder_root
                } else {
                    false
                }
            } else {
                false
            };
            let legacy_geocoder_ok = if pack_geocoder_ok {
                false
            } else {
                let geocoder_chunks = encode_geocoder_chunks(&geocoder).map_err(|err| {
                    MapstoreError::new(format!("slot {slot} geocoder chunks: {err}"))
                })?;
                geocoder_chunks.len() as u64 == summary.geocoder_chunks_count
                    && compute_chunk_component_root(ComponentKind::Geocoder, &geocoder_chunks)?
                        == geocoder_root
            };
            if !legacy_geocoder_ok && !pack_geocoder_ok {
                return Err(MapstoreError::new(format!(
                    "slot {slot} geocoder root/chunk count does not match its index"
                )));
            }
            let manifest_pack = read_manifest_geocoder_pack(&dir)?;
            if manifest_pack != summary.geocoder_pack {
                return Err(MapstoreError::new(format!(
                    "slot {slot} manifest geocoder_pack does not match its index"
                )));
            }
            validate_slot_geocoder_pack(&dir, &geocoder, summary.geocoder_pack.as_ref())?;
            if summary.router_chunks_count != 1 {
                return Err(MapstoreError::new(format!(
                    "slot {slot} router chunk count does not match its index"
                )));
            }
            let router_bytes = fs::read(dir.join("router/base.pack"))?;
            if !is_row_pack(&router_bytes) {
                return Err(MapstoreError::new(format!(
                    "slot {slot} router pack is not a row pack"
                )));
            }
            let router_summary = row::verify_row_pack_summary(&router_bytes)
                .map_err(|err| MapstoreError::new(format!("decode row pack: {err}")))?;
            if router_summary.root_hash != decode_hex32(&summary.router_records_root)?
                || router_summary.file_sha256 != decode_hex32(&summary.router_pack_sha256)?
                || router_summary.counts != summary.router_counts
            {
                return Err(MapstoreError::new(format!(
                    "slot {slot} router pack does not match its index"
                )));
            }
            let raw_len = u32::try_from(router_bytes.len())
                .map_err(|_| MapstoreError::new("router row pack exceeds u32"))?;
            let router_root = compute_chunk_component_root_single(
                ComponentKind::Router,
                summary.router_chunk_id,
                router_bytes.len() as u64,
                raw_len,
                summary.router_chunk_codec,
                summary.router_chunk_section,
                summary.router_chunk_ordinal,
                router_summary.file_sha256,
            )?;
            drop(router_bytes);
            if router_root != decode_hex32(&summary.router_root)? {
                return Err(MapstoreError::new(format!(
                    "slot {slot} router root does not match its index"
                )));
            }
            let router_manifest = read_manifest(&dir.join("router/manifest.json"))
                .map_err(|err| MapstoreError::new(format!("read slot router manifest: {err}")))?;
            if router_manifest.root_hash != hex(&router_summary.root_hash)
                || router_manifest.counts != router_summary.counts
                || router_manifest.base_sha256 != hex(&router_summary.file_sha256)
            {
                return Err(MapstoreError::new(format!(
                    "slot {slot} router pack does not match router manifest"
                )));
            }
            let metadata_path = dir.join("metadata.bin");
            let metadata = if metadata_path.exists() {
                fs::read(&metadata_path)?
            } else {
                Vec::new()
            };
            let metadata_sha = sha256_bytes(&metadata);
            if metadata_sha != decode_hex32(&summary.metadata_sha256)? {
                return Err(MapstoreError::new(format!(
                    "slot {slot} metadata.bin does not match its index"
                )));
            }
            let image_root = compute_image_root_from_parts(
                &tile_root,
                &router_root,
                &geocoder_root,
                &metadata_sha,
                &summary.region,
                &summary.version,
            )?;
            if hex(&image_root) != summary.root {
                return Err(MapstoreError::new(format!(
                    "slot {slot} image root does not match its index"
                )));
            }
        } else {
            return Err(MapstoreError::new(format!(
                "slot {slot} has an unrecognized index.bin"
            )));
        }
        Ok(meta)
    }

    pub fn install(&self, container: &Path) -> Result<InstallOutcome> {
        log::info!("installing {}", container.display());
        let index = read_index_from_file(container).map_err(|err| {
            MapstoreError::new(format!("read index {}: {err}", container.display()))
        })?;
        let header = index.header.clone();
        let root_hex = hex(&header.index_root);
        if let Some(slot) = current_slot(&self.root) {
            if let Ok(meta) = validate_slot(&self.root, &slot) {
                if meta.root == root_hex
                    && meta.version == header.version
                    && meta.region == header.region
                {
                    return Ok(InstallOutcome {
                        up_to_date: true,
                        region: header.region,
                        version: header.version,
                        root_hex,
                        slot,
                        previous: previous_slot(&self.root),
                    });
                }
            }
        }

        let mut file = File::open(container)?;
        let metadata = read_file_range(
            &mut file,
            header.metadata_offset,
            header.metadata_len,
            MAX_METADATA_LEN,
            "metadata",
        )?;
        if sha256_bytes(&metadata) != header.metadata_sha256 {
            return Err(MapstoreError::new("metadata SHA-256 mismatch"));
        }
        let stage = create_stage_dir(&self.root)?;
        let result = (|| -> Result<()> {
            if let Some((router, geocoder)) = fast_raw_chunks(&mut file, &index, &header)? {
                return materialize_fast_install(
                    &mut file, &index, &header, &metadata, &stage, router, geocoder,
                );
            }

            let decoded = read_scootiemap(container).map_err(|err| {
                MapstoreError::new(format!("read {}: {err}", container.display()))
            })?;
            let summary = decoded.summary.clone();
            if header.index_root != summary.root
                || header.tile_root != summary.tile_root
                || header.router_root != summary.router_root
                || header.geocoder_root != summary.geocoder_root
            {
                return Err(MapstoreError::new(
                    "container summary roots do not match its index header",
                ));
            }
            let scootiemap::DecodedImage {
                region: _,
                version: _,
                tiles,
                router_chunks,
                geocoder_bin,
                geocoder_pack,
                metadata,
                summary: _,
            } = decoded;
            let geocoder_pack_info = match geocoder_pack {
                Some(pack) => {
                    let summary = geocoder_pack::geocoder_pack_summary(&pack).map_err(|err| {
                        MapstoreError::new(format!("read container geocoder pack: {err}"))
                    })?;
                    if summary.file_len != pack.len() as u64 {
                        return Err(MapstoreError::new(
                            "container geocoder pack length mismatch",
                        ));
                    }
                    (Some(pack), Some(SlotGeocoderPack::from_summary(&summary)))
                }
                None => (None, None),
            };
            let (geocoder_pack, geocoder_pack_info) = geocoder_pack_info;
            let metadata_rows = mbtiles::metadata_rows(&metadata);
            mbtiles::write_mbtiles(
                &stage.join("map.mbtiles"),
                tiles.iter().map(|tile| (tile.key, tile.bytes.as_slice())),
                &metadata_rows,
            )?;
            let expected_tiles =
                tile_digest_map(tiles.iter().map(|tile| (tile.key, tile.bytes.as_slice())));
            let expected_root = tile_set_root(&expected_tiles);
            drop(expected_tiles);
            drop(tiles);
            let (digests, actual_root, _) = mbtiles::verify_tiles(&stage.join("map.mbtiles"))?;
            if digests.len() as u64 != header.tiles_count || actual_root != expected_root {
                return Err(MapstoreError::new(
                    "materialized MBTiles tile set root does not match container tiles",
                ));
            }

            if router_chunks.len() as u64 != header.router_chunks_count {
                return Err(MapstoreError::new("router chunk count mismatch"));
            }
            let router_path = stage.join("router/base.pack");
            let row_pack_chunk = router_chunks.len() == 1
                && router_chunks[0].codec == CODEC_RAW
                && is_row_pack(&router_chunks[0].bytes);
            let (records, pack_summary) = if row_pack_chunk {
                let chunk = router_chunks.into_iter().next().unwrap();
                let (records, summary) = row::decode_row_pack(&chunk.bytes)
                    .map_err(|err| MapstoreError::new(format!("decode row pack: {err}")))?;
                let raw_len = u32::try_from(chunk.bytes.len())
                    .map_err(|_| MapstoreError::new("router row pack exceeds u32"))?;
                if chunk.raw_len != raw_len
                    || chunk.sha256 != summary.file_sha256
                    || canonical_records_root(&records)? != summary.root_hash
                {
                    return Err(MapstoreError::new(
                        "router row pack chunk metadata mismatch",
                    ));
                }
                let component_chunk = ComponentChunk {
                    id: chunk.id,
                    bytes: chunk.bytes,
                    raw_len,
                    sha256: chunk.sha256,
                    codec: chunk.codec,
                    section: chunk.section,
                    ordinal: chunk.ordinal,
                };
                if compute_chunk_component_root(
                    ComponentKind::Router,
                    std::slice::from_ref(&component_chunk),
                )? != header.router_root
                {
                    return Err(MapstoreError::new(
                        "router row pack component root mismatch",
                    ));
                }
                write_file_synced(&router_path, &component_chunk.bytes)?;
                (records, summary)
            } else {
                let mut chunks: Vec<Pack3Chunk> = router_chunks
                    .into_iter()
                    .map(|chunk| Pack3Chunk {
                        id: chunk.id,
                        bytes: chunk.bytes,
                        raw_len: chunk.raw_len,
                        sha256: chunk.sha256,
                        section: chunk.section,
                        ordinal: chunk.ordinal,
                    })
                    .collect();
                chunks.sort_by_key(|chunk| (chunk.section, chunk.ordinal));
                write_router_pack(&router_path, chunks)?;
                read_router_pack_records(&router_path)?
            };
            write_router_manifest(
                &stage,
                &header.region,
                &header.version,
                &metadata,
                &records,
                &pack_summary,
            )?;
            drop(records);

            if geocoder_bin.len() as u64 != header.geocoder_bin_len
                || sha256_bytes(&geocoder_bin) != header.geocoder_bin_sha256
            {
                return Err(MapstoreError::new(
                    "decoded geocoder.bin does not match header length/hash",
                ));
            }
            write_file_synced(&stage.join("geocoder.bin"), &geocoder_bin)?;
            drop(geocoder_bin);
            if let Some(pack) = &geocoder_pack {
                write_file_synced(&stage.join("geocoder.pack"), pack)?;
            }
            if !metadata.is_empty() {
                write_file_synced(&stage.join("metadata.bin"), &metadata)?;
            }
            write_slot_manifest(
                &stage,
                &header.region,
                &header.version,
                &header.index_root,
                &header.tile_root,
                &header.router_root,
                &header.geocoder_root,
                &metadata,
                geocoder_pack_info.as_ref(),
            )?;
            write_index_file(&stage.join("index.bin"), &index)
                .map_err(|err| MapstoreError::new(format!("write index.bin: {err}")))?;
            File::open(stage.join("index.bin"))?.sync_all()?;
            Ok(())
        })();
        if let Err(err) = result {
            cleanup_stage(&stage);
            return Err(err);
        }

        let slot = match publish_stage(&self.root, &stage, &root_hex) {
            Ok(slot) => slot,
            Err(err) => {
                cleanup_stage(&stage);
                return Err(err);
            }
        };
        let previous = activate_slot(&self.root, &slot)?;
        if let Err(err) = gc_old_slots(&self.root) {
            log::warn!("mapstore GC failed after install: {err}");
        }
        Ok(InstallOutcome {
            up_to_date: false,
            region: header.region,
            version: header.version,
            root_hex,
            slot,
            previous,
        })
    }

    pub fn update(&self, target: &str) -> Result<UpdateStats> {
        let reader = open_target(target)?;
        self.update_from_reader(reader.as_ref())
    }

    pub fn update_from_reader(&self, reader: &dyn RangeReader) -> Result<UpdateStats> {
        let mut noop = |_: &UpdateProgress| {};
        self.update_from_reader_with_progress(reader, &mut noop)
    }

    pub fn update_from_reader_with_progress(
        &self,
        reader: &dyn RangeReader,
        progress: &mut dyn FnMut(&UpdateProgress),
    ) -> Result<UpdateStats> {
        self.update_from_reader_with_progress_and_sha(reader, None, progress)
    }

    pub fn update_from_reader_with_sha(
        &self,
        reader: &dyn RangeReader,
        expected_sha256: Option<[u8; 32]>,
    ) -> Result<UpdateStats> {
        let mut noop = |_: &UpdateProgress| {};
        self.update_from_reader_with_progress_and_sha(reader, expected_sha256, &mut noop)
    }

    pub fn update_from_reader_with_progress_and_sha(
        &self,
        reader: &dyn RangeReader,
        expected_sha256: Option<[u8; 32]>,
        progress: &mut dyn FnMut(&UpdateProgress),
    ) -> Result<UpdateStats> {
        let active_slot = current_slot(&self.root)
            .ok_or_else(|| MapstoreError::new("no active map installed; run install first"))?;
        let local_meta = validate_slot(&self.root, &active_slot)?;
        let active_dir = self.root.join(&active_slot);

        let total_file_len = reader.len();
        if total_file_len < 8 {
            return Err(MapstoreError::new(format!(
                "target is too short for a map container ({total_file_len} bytes)"
            )));
        }
        let prefix_len = total_file_len.min(32) as usize;
        let prefix_bytes = read_range(reader, 0, prefix_len as u64, 32, "target prefix")?;
        if prefix_bytes.starts_with(&patch::PATCH_MAGIC[..]) {
            return self.apply_patch_update(
                &active_slot,
                &active_dir,
                reader,
                &prefix_bytes,
                expected_sha256,
                progress,
            );
        }
        if prefix_len < 32 {
            return Err(MapstoreError::new(format!(
                "target is too short for a scootiemap header ({total_file_len} bytes)"
            )));
        }
        let mut prefix = [0u8; 32];
        prefix.copy_from_slice(&prefix_bytes);
        let mut fetch = Fetch::new(reader);
        fetch.bytes = 32;
        let header = header_from_reader(&mut fetch, &prefix)?;
        let report_download = |progress: &mut dyn FnMut(&UpdateProgress), fetched: u64| {
            progress(&UpdateProgress {
                stage: UpdateStage::Downloading,
                fetched_bytes: fetched,
                total_bytes: total_file_len,
            });
        };
        report_download(progress, fetch.bytes);
        let target_root_hex = hex(&header.index_root);
        if target_root_hex == local_meta.root {
            return Ok(UpdateStats {
                up_to_date: true,
                target_version: header.version,
                target_root: target_root_hex,
                slot: active_slot,
                fetched_bytes: fetch.bytes,
                ..UpdateStats::default()
            });
        }
        let local_index = load_active_index(&active_dir, &local_meta)?;
        let (changed, local_metadata_sha, local_tiles) = match &local_index {
            ActiveIndex::Full(index) => (
                compare_bucket_roots(index, &header),
                index.header.metadata_sha256,
                local_tile_digests(index)?,
            ),
            ActiveIndex::Summary(summary) => {
                let mut changed = Vec::new();
                for component in ComponentKind::ALL {
                    for bucket in 0..BUCKET_COUNT {
                        changed.push((component, bucket));
                    }
                }
                let metadata_sha = decode_hex32(&summary.metadata_sha256)?;
                let (tiles, _, _) = mbtiles::verify_tiles(&active_dir.join("map.mbtiles"))?;
                (changed, metadata_sha, tiles)
            }
        };
        let mut buckets: [Vec<BucketTable>; scootiemap::COMPONENT_COUNT] =
            std::array::from_fn(|_| Vec::with_capacity(BUCKET_COUNT));
        for component in ComponentKind::ALL {
            for bucket in 0..BUCKET_COUNT {
                let table = if changed.iter().any(|(c, b)| *c == component && *b == bucket) {
                    let desc = header.buckets[component.index()][bucket];
                    let compressed = if desc.compressed_len == 0 {
                        Vec::new()
                    } else {
                        fetch.read(
                            desc.offset,
                            desc.compressed_len as u64,
                            MAX_BUCKET_TABLE_LEN,
                            "bucket table",
                        )?
                    };
                    read_bucket_table_from_bytes(&compressed, &header, component, bucket).map_err(
                        |err| {
                            MapstoreError::new(format!(
                                "read {} bucket {bucket} table: {err}",
                                component.name()
                            ))
                        },
                    )?
                } else {
                    match &local_index {
                        ActiveIndex::Full(index) => {
                            index.buckets[component.index()][bucket].clone()
                        }
                        ActiveIndex::Summary(_) => {
                            return Err(MapstoreError::new(
                                "internal: unchanged bucket missing from slot summary",
                            ))
                        }
                    }
                };
                buckets[component.index()].push(table);
            }
        }
        let target_index = build_target_index(header.clone(), buckets)?;
        report_download(progress, fetch.bytes);

        // Tiles are applied row-wise into a copy of the active MBTiles file.
        let target_tiles = target_tile_digests(&target_index)?;
        let target_tile_root = tile_set_root(&target_tiles);
        let target_tile_entries = tile_entries(&target_index)?;
        drop(local_index);

        let mut deletes: Vec<TileKey> = Vec::new();
        for key in local_tiles.keys() {
            if !target_tiles.contains_key(key) {
                deletes.push(*key);
            }
        }
        let mut needed_tiles: Vec<(TileKey, u64, u64, [u8; 32])> = Vec::new();
        let mut tiles_changed = 0u64;
        let mut tiles_added = 0u64;
        let mut tiles_unchanged = 0u64;
        for entry in &target_tile_entries {
            match local_tiles.get(&entry.key) {
                Some(old) if *old == entry.sha256 => tiles_unchanged += 1,
                Some(_) => {
                    tiles_changed += 1;
                    needed_tiles.push((entry.key, entry.data_offset, entry.data_len, entry.sha256));
                }
                None => {
                    tiles_added += 1;
                    needed_tiles.push((entry.key, entry.data_offset, entry.data_len, entry.sha256));
                }
            }
        }

        let stage = create_stage_dir(&self.root)?;
        let result = (|| -> Result<UpdateStats> {
            let stage_mbtiles = stage.join("map.mbtiles");
            mbtiles::copy_mbtiles(&active_dir.join("map.mbtiles"), &stage_mbtiles)?;
            let mut conn = Connection::open(&stage_mbtiles)?;
            conn.execute_batch("PRAGMA journal_mode = DELETE; PRAGMA synchronous = FULL;")?;
            let tx = conn.transaction()?;
            {
                let mut delete_stmt = tx.prepare(
                    "DELETE FROM tiles WHERE zoom_level = ?1 AND tile_column = ?2 AND tile_row = ?3",
                )?;
                for key in &deletes {
                    delete_stmt.execute(params![
                        i64::from(key.z),
                        i64::from(key.x),
                        i64::from(key.y)
                    ])?;
                }
                let mut upsert = tx.prepare(
                    "INSERT OR REPLACE INTO tiles (zoom_level, tile_column, tile_row, tile_data) \
                     VALUES (?1, ?2, ?3, ?4)",
                )?;
                for (key, offset, len, digest) in &needed_tiles {
                    let bytes = fetch.read(*offset, *len, MAX_TILE_LEN, "tile")?;
                    if sha256_bytes(&bytes) != *digest {
                        return Err(MapstoreError::new(format!(
                            "target tile {} SHA-256 mismatch",
                            mbtiles::key_label(*key)
                        )));
                    }
                    upsert.execute(params![
                        i64::from(key.z),
                        i64::from(key.x),
                        i64::from(key.y),
                        bytes.as_slice()
                    ])?;
                    report_download(progress, fetch.bytes);
                }
            }
            tx.commit()?;
            drop(conn);
            File::open(&stage_mbtiles)?.sync_all()?;
            let (digests, actual_root, tile_bytes) = mbtiles::verify_tiles(&stage_mbtiles)?;
            if digests.len() as u64 != header.tiles_count || actual_root != target_tile_root {
                return Err(MapstoreError::new(
                    "updated MBTiles tile set root does not match target",
                ));
            }
            let fetched_tile_bytes: u64 = needed_tiles.iter().map(|entry| entry.2).sum();
            let reused_tile_bytes = tile_bytes.saturating_sub(fetched_tile_bytes);

            // Router pack: reuse unchanged local chunks, fetch changed chunks.
            let target_router_entries = chunk_entries(&target_index, ComponentKind::Router)?;
            if target_router_entries.len() as u64 != header.router_chunks_count {
                return Err(MapstoreError::new("router chunk count mismatch"));
            }
            let router_path = stage.join("router/base.pack");
            let (
                router_records,
                router_summary,
                router_reused,
                router_fetched,
                reused_router_bytes,
            ) = if target_router_entries.len() == 1 && target_router_entries[0].codec == CODEC_RAW {
                let entry = &target_router_entries[0];
                let local_base = fs::read(active_dir.join("router/base.pack"))?;
                let can_reuse = is_row_pack(&local_base)
                    && local_base.len() as u64 == entry.data_len
                    && u32::try_from(local_base.len()).ok() == Some(entry.raw_len)
                    && sha256_bytes(&local_base) == entry.sha256;
                let (bytes, reused) = if can_reuse {
                    (local_base, true)
                } else {
                    let bytes = fetch.read(
                        entry.data_offset,
                        entry.data_len,
                        MAX_CHUNK_STORED_LEN,
                        "router chunk",
                    )?;
                    if sha256_bytes(&bytes) != entry.sha256 {
                        return Err(MapstoreError::new(format!(
                            "target router chunk {} SHA-256 mismatch",
                            entry.id
                        )));
                    }
                    report_download(progress, fetch.bytes);
                    (bytes, false)
                };
                if !is_row_pack(&bytes) {
                    return Err(MapstoreError::new(
                        "unsupported raw router chunk (expected row pack)",
                    ));
                }
                let (records, summary) = decode_router_pack_bytes(&bytes)?;
                let raw_len = u32::try_from(bytes.len())
                    .map_err(|_| MapstoreError::new("router row pack exceeds u32"))?;
                if raw_len != entry.raw_len || summary.file_sha256 != entry.sha256 {
                    return Err(MapstoreError::new("router row pack metadata mismatch"));
                }
                write_file_synced(&router_path, &bytes)?;
                let reused_count = u64::from(reused);
                let reused_bytes = if reused { entry.data_len } else { 0 };
                (
                    records,
                    summary,
                    reused_count,
                    1 - reused_count,
                    reused_bytes,
                )
            } else {
                let local_router = {
                    let local_bytes = fs::read(active_dir.join("router/base.pack"))?;
                    if local_bytes.starts_with(pack3::PACK3_MAGIC) {
                        pack3::parse_pack3(&local_bytes)
                            .map_err(|err| MapstoreError::new(format!("read router pack: {err}")))?
                    } else {
                        Vec::new()
                    }
                };
                let mut local_router_by_id: HashMap<u64, Pack3Chunk> = HashMap::new();
                for chunk in local_router {
                    local_router_by_id.insert(chunk.id, chunk);
                }
                let mut router_chunks = Vec::with_capacity(target_router_entries.len());
                let mut router_reused = 0u64;
                let mut reused_router_bytes = 0u64;
                for entry in &target_router_entries {
                    if entry.codec != CODEC_ZSTD {
                        return Err(MapstoreError::new(format!(
                            "unsupported router chunk codec {}",
                            entry.codec
                        )));
                    }
                    let chunk = if let Some(mut local) = local_router_by_id.remove(&entry.id) {
                        let same = local.sha256 == entry.sha256
                            && local.raw_len == entry.raw_len
                            && local.bytes.len() as u64 == entry.data_len;
                        if same {
                            router_reused += 1;
                            reused_router_bytes += entry.data_len;
                            local.section = entry.section;
                            local.ordinal = entry.ordinal;
                            local
                        } else {
                            fetch_router_chunk(&mut fetch, entry)?
                        }
                    } else {
                        fetch_router_chunk(&mut fetch, entry)?
                    };
                    if chunk.id != entry.id
                        || chunk.sha256 != entry.sha256
                        || chunk.raw_len != entry.raw_len
                        || chunk.bytes.len() as u64 != entry.data_len
                    {
                        return Err(MapstoreError::new("router chunk mismatch"));
                    }
                    router_chunks.push(chunk);
                    report_download(progress, fetch.bytes);
                }
                drop(local_router_by_id);
                let router_fetched = target_router_entries.len() as u64 - router_reused;
                router_chunks.sort_by_key(|chunk| (chunk.section, chunk.ordinal));
                let mut router_ids = std::collections::HashSet::new();
                for chunk in &router_chunks {
                    if !router_ids.insert(chunk.id) {
                        return Err(MapstoreError::new("duplicate router chunk id"));
                    }
                }
                write_router_pack(&router_path, router_chunks)?;
                let (records, summary) = read_router_pack_records(&router_path)?;
                (
                    records,
                    summary,
                    router_reused,
                    router_fetched,
                    reused_router_bytes,
                )
            };

            // Geocoder: raw SCRGEO1 pack chunk or legacy SMGC chunks.
            let target_geocoder_entries = chunk_entries(&target_index, ComponentKind::Geocoder)?;
            if target_geocoder_entries.len() as u64 != header.geocoder_chunks_count {
                return Err(MapstoreError::new("geocoder chunk count mismatch"));
            }
            let (
                geocoder_bin,
                geocoder_pack_bytes,
                geocoder_slot_pack,
                geocoder_reused,
                reused_geocoder_bytes,
            ) = if target_geocoder_entries.len() == 1
                && target_geocoder_entries[0].codec == CODEC_RAW
            {
                let entry = &target_geocoder_entries[0];
                let local_pack = fs::read(active_dir.join("geocoder.pack")).ok();
                let can_reuse = local_pack.as_ref().is_some_and(|pack| {
                    pack.len() as u64 == entry.data_len
                        && u32::try_from(pack.len()).ok() == Some(entry.raw_len)
                        && sha256_bytes(pack) == entry.sha256
                });
                let (pack, reused) = if can_reuse {
                    (local_pack.unwrap(), true)
                } else {
                    let bytes = fetch.read(
                        entry.data_offset,
                        entry.data_len,
                        MAX_CHUNK_STORED_LEN,
                        "geocoder pack",
                    )?;
                    if sha256_bytes(&bytes) != entry.sha256 {
                        return Err(MapstoreError::new("target geocoder pack SHA-256 mismatch"));
                    }
                    report_download(progress, fetch.bytes);
                    (bytes, false)
                };
                if !pack.starts_with(geocoder_pack::GEOCODER_PACK_MAGIC) {
                    return Err(MapstoreError::new(
                        "target raw geocoder chunk is not a SCRGEO1 pack",
                    ));
                }
                let raw_len = u32::try_from(pack.len())
                    .map_err(|_| MapstoreError::new("geocoder pack exceeds u32"))?;
                if raw_len != entry.raw_len {
                    return Err(MapstoreError::new(
                        "target geocoder pack chunk metadata mismatch",
                    ));
                }
                let summary = geocoder_pack::geocoder_pack_summary(&pack).map_err(|err| {
                    MapstoreError::new(format!("read target geocoder pack: {err}"))
                })?;
                let bin = if reused {
                    match fs::read(active_dir.join("geocoder.bin")) {
                        Ok(bin)
                            if bin.len() as u64 == header.geocoder_bin_len
                                && sha256_bytes(&bin) == header.geocoder_bin_sha256 =>
                        {
                            bin
                        }
                        _ => geocoder_pack::materialize_smgc_v1(&pack).map_err(|err| {
                            MapstoreError::new(format!("materialize target geocoder.bin: {err}"))
                        })?,
                    }
                } else {
                    geocoder_pack::materialize_smgc_v1(&pack).map_err(|err| {
                        MapstoreError::new(format!("materialize target geocoder.bin: {err}"))
                    })?
                };
                let reused_bytes = if reused { entry.data_len } else { 0 };
                (
                    bin,
                    Some(pack),
                    Some(SlotGeocoderPack::from_summary(&summary)),
                    u64::from(reused),
                    reused_bytes,
                )
            } else {
                let local_geocoder_bin = fs::read(active_dir.join("geocoder.bin"))?;
                let local_geocoder_chunks = scootiemap::encode_geocoder_chunks(&local_geocoder_bin)
                    .map_err(|err| MapstoreError::new(format!("chunk local geocoder: {err}")))?;
                drop(local_geocoder_bin);
                let mut local_geocoder_by_id: HashMap<u64, scootiemap::ComponentChunk> =
                    HashMap::new();
                for chunk in local_geocoder_chunks {
                    local_geocoder_by_id.insert(chunk.id, chunk);
                }
                let mut geocoder_chunks = Vec::with_capacity(target_geocoder_entries.len());
                let mut geocoder_reused = 0u64;
                let mut reused_geocoder_bytes = 0u64;
                for entry in &target_geocoder_entries {
                    let local = local_geocoder_by_id.remove(&entry.id);
                    let bytes = match local {
                        Some(local)
                            if local.sha256 == entry.sha256
                                && local.raw_len == entry.raw_len
                                && local.codec == entry.codec =>
                        {
                            geocoder_reused += 1;
                            reused_geocoder_bytes += entry.data_len;
                            local.bytes
                        }
                        _ => {
                            let bytes = fetch.read(
                                entry.data_offset,
                                entry.data_len,
                                MAX_CHUNK_STORED_LEN,
                                "geocoder chunk",
                            )?;
                            if sha256_bytes(&bytes) != entry.sha256 {
                                return Err(MapstoreError::new(
                                    "target geocoder chunk SHA-256 mismatch",
                                ));
                            }
                            bytes
                        }
                    };
                    geocoder_chunks.push(scootiemap::ComponentChunk {
                        id: entry.id,
                        bytes,
                        raw_len: entry.raw_len,
                        sha256: entry.sha256,
                        codec: entry.codec,
                        section: entry.section,
                        ordinal: entry.ordinal,
                    });
                    report_download(progress, fetch.bytes);
                }
                drop(local_geocoder_by_id);
                geocoder_chunks.sort_by_key(|chunk| (chunk.section, chunk.ordinal));
                let geocoder_bin =
                    scootiemap::decode_geocoder_chunks(&geocoder_chunks).map_err(|err| {
                        MapstoreError::new(format!("decode target geocoder chunks: {err}"))
                    })?;
                drop(geocoder_chunks);
                (
                    geocoder_bin,
                    None,
                    None,
                    geocoder_reused,
                    reused_geocoder_bytes,
                )
            };
            if geocoder_bin.len() as u64 != header.geocoder_bin_len
                || sha256_bytes(&geocoder_bin) != header.geocoder_bin_sha256
            {
                return Err(MapstoreError::new(
                    "target geocoder.bin does not match target header",
                ));
            }
            write_file_synced(&stage.join("geocoder.bin"), &geocoder_bin)?;
            drop(geocoder_bin);
            if let Some(pack) = &geocoder_pack_bytes {
                write_file_synced(&stage.join("geocoder.pack"), pack)?;
            }
            drop(geocoder_pack_bytes);
            let geocoder_fetched = target_geocoder_entries.len() as u64 - geocoder_reused;

            // Metadata: reuse the stored raw bytes when the target hash matches.
            let metadata = if header.metadata_sha256 == local_metadata_sha {
                let local_path = active_dir.join("metadata.bin");
                match fs::read(&local_path) {
                    Ok(bytes) if sha256_bytes(&bytes) == header.metadata_sha256 => bytes,
                    _ => {
                        let bytes = fetch.read(
                            header.metadata_offset,
                            header.metadata_len,
                            MAX_METADATA_LEN,
                            "metadata",
                        )?;
                        if sha256_bytes(&bytes) != header.metadata_sha256 {
                            return Err(MapstoreError::new("target metadata SHA-256 mismatch"));
                        }
                        bytes
                    }
                }
            } else {
                let bytes = fetch.read(
                    header.metadata_offset,
                    header.metadata_len,
                    MAX_METADATA_LEN,
                    "metadata",
                )?;
                if sha256_bytes(&bytes) != header.metadata_sha256 {
                    return Err(MapstoreError::new("target metadata SHA-256 mismatch"));
                }
                bytes
            };
            if !metadata.is_empty() {
                write_file_synced(&stage.join("metadata.bin"), &metadata)?;
            }
            progress(&UpdateProgress {
                stage: UpdateStage::Verifying,
                fetched_bytes: fetch.bytes,
                total_bytes: total_file_len,
            });
            write_slot_manifest(
                &stage,
                &header.region,
                &header.version,
                &header.index_root,
                &header.tile_root,
                &header.router_root,
                &header.geocoder_root,
                &metadata,
                geocoder_slot_pack.as_ref(),
            )?;
            write_router_manifest(
                &stage,
                &header.region,
                &header.version,
                &metadata,
                &router_records,
                &router_summary,
            )?;
            write_index_file(&stage.join("index.bin"), &target_index)
                .map_err(|err| MapstoreError::new(format!("write target index.bin: {err}")))?;
            File::open(stage.join("index.bin"))?.sync_all()?;
            let check_index = read_index_file(&stage.join("index.bin"))
                .map_err(|err| MapstoreError::new(format!("verify written index.bin: {err}")))?;
            if check_index.header.index_root != header.index_root {
                return Err(MapstoreError::new(
                    "written index.bin root does not match target header",
                ));
            }

            Ok(UpdateStats {
                up_to_date: false,
                target_version: header.version.clone(),
                target_root: target_root_hex.clone(),
                slot: String::new(),
                changed_buckets: changed.len(),
                tiles_changed,
                tiles_added,
                tiles_removed: deletes.len() as u64,
                tiles_unchanged,
                router_chunks_reused: router_reused,
                router_chunks_fetched: router_fetched,
                geocoder_chunks_reused: geocoder_reused,
                geocoder_chunks_fetched: geocoder_fetched,
                fetched_bytes: fetch.bytes,
                reused_bytes: reused_tile_bytes + reused_router_bytes + reused_geocoder_bytes,
            })
        })();
        let mut stats = match result {
            Ok(stats) => stats,
            Err(err) => {
                cleanup_stage(&stage);
                return Err(err);
            }
        };

        progress(&UpdateProgress {
            stage: UpdateStage::Installing,
            fetched_bytes: stats.fetched_bytes,
            total_bytes: total_file_len,
        });
        let slot_name = match publish_stage(&self.root, &stage, &target_root_hex) {
            Ok(slot) => slot,
            Err(err) => {
                cleanup_stage(&stage);
                return Err(err);
            }
        };
        activate_slot(&self.root, &slot_name)?;
        if let Err(err) = gc_old_slots(&self.root) {
            log::warn!("mapstore GC failed after update: {err}");
        }
        stats.slot = slot_name;
        Ok(stats)
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_patch_update(
        &self,
        active_slot: &str,
        active_dir: &Path,
        reader: &dyn RangeReader,
        prefix: &[u8],
        expected_sha256: Option<[u8; 32]>,
        progress: &mut dyn FnMut(&UpdateProgress),
    ) -> Result<UpdateStats> {
        let local_meta = validate_slot(&self.root, active_slot)?;
        let old_router_sha = read_manifest(&active_dir.join("router/manifest.json"))
            .map_err(|err| MapstoreError::new(format!("read active router manifest: {err}")))?
            .base_sha256;
        let total_len = reader.len();
        if total_len > MAX_PATCH_LEN {
            return Err(MapstoreError::new(format!(
                "patch length {total_len} exceeds bound {MAX_PATCH_LEN}"
            )));
        }
        let patch_size = usize::try_from(total_len)
            .map_err(|_| MapstoreError::new("patch length does not fit memory"))?;
        let mut patch_bytes = vec![0u8; patch_size];
        let initial = prefix.len().min(patch_size);
        patch_bytes[..initial].copy_from_slice(&prefix[..initial]);
        let mut downloaded = initial as u64;
        progress(&UpdateProgress {
            stage: UpdateStage::Downloading,
            fetched_bytes: downloaded,
            total_bytes: total_len,
        });
        while downloaded < total_len {
            let step = (total_len - downloaded).min(PATCH_READ_STEP) as usize;
            let start = downloaded as usize;
            read_exact_at(reader, downloaded, &mut patch_bytes[start..start + step]).map_err(
                |err| MapstoreError::new(format!("read patch range at {downloaded}: {err}")),
            )?;
            downloaded += step as u64;
            progress(&UpdateProgress {
                stage: UpdateStage::Downloading,
                fetched_bytes: downloaded,
                total_bytes: total_len,
            });
        }
        if let Some(expected) = expected_sha256 {
            if sha256_bytes(&patch_bytes) != expected {
                return Err(MapstoreError::new(
                    "patch SHA-256 does not match session digest",
                ));
            }
        }
        report_apply_progress(progress, 1);

        let base_pack_file = File::open(active_dir.join("router/base.pack"))?;
        let base_pack_bytes = unsafe { memmap2::MmapOptions::new().map(&base_pack_file)? };
        report_apply_progress(progress, 4);
        let mut legacy_base_records: Option<Vec<RawRecord>> = None;
        let (patch, base_ctx, target_ctx, base_root) = if is_row_pack(&base_pack_bytes) {
            let mut decode_last = 6u64;
            let decoded = patch::decode_patch_with_base_row_pack_with_progress(
                &patch_bytes,
                &base_pack_bytes,
                &mut |done, total| {
                    let pct = 6 + (done * 28).checked_div(total).unwrap_or(28);
                    if pct > decode_last {
                        decode_last = pct;
                        report_apply_progress(progress, pct);
                    }
                },
            )
            .map_err(|err| MapstoreError::new(format!("decode patch: {err}")))?;
            report_apply_progress(progress, 34);
            decoded
        } else {
            let (records, base_summary) = decode_router_pack_bytes(&base_pack_bytes)?;
            let patch = patch::decode_patch_with_base(&patch_bytes, &records)
                .map_err(|err| MapstoreError::new(format!("decode patch: {err}")))?;
            let base_root = base_summary.root_hash;
            legacy_base_records = Some(records);
            report_apply_progress(progress, 34);
            (
                patch,
                row::RowRefContext::new(),
                row::RowRefContext::new(),
                base_root,
            )
        };
        drop(patch_bytes);
        if let Some(source) = patch.source_root {
            if source != decode_hex32(&local_meta.root)? {
                return Err(MapstoreError::new("patch source image root mismatch"));
            }
        }
        if let Some(source_records) = patch.source_records_root {
            if source_records != base_root {
                return Err(MapstoreError::new("patch source record root mismatch"));
            }
        }
        let target_root_hex = hex(&patch.target_root);
        if target_root_hex == local_meta.root {
            return Ok(UpdateStats {
                up_to_date: true,
                target_version: patch.version,
                target_root: target_root_hex,
                slot: active_slot.to_string(),
                fetched_bytes: total_len,
                ..UpdateStats::default()
            });
        }

        let stage = create_stage_dir(&self.root)?;
        let mut syncs = BackgroundSync::new();
        let router_path = stage.join("router/base.pack");
        let router_result = if let Some(base_records) = legacy_base_records.take() {
            report_apply_progress(progress, 36);
            (|| -> Result<row::RowPackApplyResult> {
                let target_records = patch::apply_patch(&base_records, &patch)
                    .map_err(|err| MapstoreError::new(format!("apply router patch: {err}")))?;
                drop(base_records);
                let new_router_pack = row::encode_row_pack(&target_records)
                    .map_err(|err| MapstoreError::new(format!("encode router row pack: {err}")))?;
                let summary = row::row_pack_summary(&new_router_pack).map_err(|err| {
                    MapstoreError::new(format!("summarize router row pack: {err}"))
                })?;
                if summary.root_hash != patch.router_records_root {
                    return Err(MapstoreError::new("patch target record root mismatch"));
                }
                if summary.counts != patch.target_counts {
                    return Err(MapstoreError::new("patch target record counts mismatch"));
                }
                if summary.file_sha256 != patch.router_pack_sha256 {
                    return Err(MapstoreError::new("patch target row pack SHA-256 mismatch"));
                }
                let raw_len = u32::try_from(new_router_pack.len())
                    .map_err(|_| MapstoreError::new("router row pack exceeds u32"))?;
                if compute_chunk_component_root_single(
                    ComponentKind::Router,
                    patch.router_chunk_id,
                    new_router_pack.len() as u64,
                    raw_len,
                    patch.router_chunk_codec,
                    patch.router_chunk_section,
                    patch.router_chunk_ordinal,
                    summary.file_sha256,
                )? != patch.router_root
                {
                    return Err(MapstoreError::new(
                        "patch target router component root mismatch",
                    ));
                }
                write_file(&router_path, &new_router_pack)?;
                let file_len = new_router_pack.len() as u64;
                let bucket_roots = compute_bucket_roots(&target_records);
                Ok(row::RowPackApplyResult {
                    summary,
                    file_len,
                    bucket_roots,
                })
            })()
        } else {
            let mut apply_last = 35u64;
            report_apply_progress(progress, 35);
            let fast = patch::apply_patch_to_row_pack_file_fast_with_progress(
                &base_pack_bytes,
                &patch,
                &target_ctx,
                &router_path,
                &mut |done, total| {
                    let pct = 35 + (done * 38).checked_div(total).unwrap_or(38);
                    if pct > apply_last {
                        apply_last = pct;
                        report_apply_progress(progress, pct);
                    }
                },
            );
            let applied = match fast {
                Ok(applied) => applied,
                Err(_) => patch::apply_patch_to_row_pack_file_with_progress(
                    &base_pack_bytes,
                    &patch,
                    &base_ctx,
                    &target_ctx,
                    &router_path,
                    &mut |done, total| {
                        let pct = 35 + (done * 38).checked_div(total).unwrap_or(38);
                        if pct > apply_last {
                            apply_last = pct;
                            report_apply_progress(progress, pct);
                        }
                    },
                )
                .map_err(|err| MapstoreError::new(format!("apply router patch: {err}")))?,
            };
            report_apply_progress(progress, 74);
            Ok(applied)
        };
        report_apply_progress(progress, 75);
        let router_out = match router_result {
            Ok(out) => out,
            Err(err) => {
                cleanup_stage(&stage);
                return Err(err);
            }
        };
        syncs.start(&router_path);
        drop(base_ctx);
        drop(target_ctx);
        let router_reused = if old_router_sha.is_empty() {
            u64::from(router_out.summary.file_sha256 == sha256_bytes(&base_pack_bytes))
        } else {
            u64::from(old_router_sha == hex(&router_out.summary.file_sha256))
        };
        drop(base_pack_bytes);
        let router_fetched = 1 - router_reused;

        let result = (|| -> Result<UpdateStats> {
            let old_mbtiles = active_dir.join("map.mbtiles");

            report_apply_progress(progress, 78);
            let mut legacy_geocoder_bin: Option<Vec<u8>> = None;
            let old_pack_meta = read_manifest_geocoder_pack(active_dir)?;
            let (geocoder_reused, geocoder_fetched) = if patch_uses_geocoder_pack(&patch) {
                let pack_path = stage.join("geocoder.pack");
                let (old_pack_mmap, old_pack_owned): (Option<memmap2::Mmap>, Option<Vec<u8>>) =
                    match File::open(active_dir.join("geocoder.pack")) {
                        Ok(file) => (
                            Some(unsafe { memmap2::MmapOptions::new().map(&file)? }),
                            None,
                        ),
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                            let old_bin = fs::read(active_dir.join("geocoder.bin"))?;
                            (
                                None,
                                Some(geocoder_pack::package_geocoder(&old_bin).map_err(|err| {
                                    MapstoreError::new(format!("package local geocoder.bin: {err}"))
                                })?),
                            )
                        }
                        Err(err) => return Err(err.into()),
                    };
                let old_pack = old_pack_mmap
                    .as_deref()
                    .or(old_pack_owned.as_deref())
                    .expect("old geocoder pack loaded");
                let mut geo_last = 78u64;
                let fast = patch::apply_patch_to_geocoder_pack_file_fast(
                    old_pack,
                    &patch,
                    &pack_path,
                    &mut |done, total| {
                        let pct = 78 + (done * 6).checked_div(total).unwrap_or(6);
                        if pct > geo_last {
                            geo_last = pct;
                            report_apply_progress(progress, pct);
                        }
                    },
                );
                let pack_summary = match fast {
                    Ok(summary) => summary,
                    Err(_) => {
                        patch::apply_patch_to_geocoder_pack_file(old_pack, &patch, &pack_path)
                            .map_err(|err| {
                                MapstoreError::new(format!("apply geocoder patch: {err}"))
                            })?
                    }
                };
                syncs.start(&pack_path);
                report_apply_progress(progress, 84);
                let new_meta =
                    geocoder_pack_chunk_meta(pack_summary.file_len, pack_summary.file_sha256)?;
                let pack_root = compute_chunk_component_root_single(
                    ComponentKind::Geocoder,
                    new_meta.id,
                    pack_summary.file_len,
                    new_meta.raw_len,
                    new_meta.codec,
                    new_meta.section,
                    new_meta.ordinal,
                    new_meta.sha256,
                )?;
                let pack_matches =
                    patch.geocoder_chunks_count == 1 && pack_root == patch.geocoder_root;
                let old_reused = match old_pack_meta.as_ref() {
                    Some(meta) => {
                        meta.len == pack_summary.file_len
                            && meta.sha256 == hex(&pack_summary.file_sha256)
                            && meta.index_sha256 == hex(&pack_summary.index_sha256)
                    }
                    None => {
                        let old_meta = geocoder_pack_chunk_meta(
                            old_pack.len() as u64,
                            sha256_bytes(old_pack),
                        )?;
                        old_meta.id == new_meta.id
                            && old_meta.sha256 == new_meta.sha256
                            && old_meta.raw_len == new_meta.raw_len
                            && old_meta.codec == new_meta.codec
                    }
                };
                drop(old_pack_mmap);
                drop(old_pack_owned);
                if pack_matches {
                    let reused = u64::from(old_reused);
                    let fetched = 1 - reused;
                    report_apply_progress(progress, 86);
                    let bin_len = geocoder_pack::materialize_smgc_v1_pack_file_to_file_fast(
                        &pack_path,
                        &stage.join("geocoder.bin"),
                    )
                    .map_err(|err| {
                        MapstoreError::new(format!("materialize geocoder.bin: {err}"))
                    })?;
                    if bin_len != patch.geocoder_bin_len {
                        return Err(MapstoreError::new(
                            "patch target geocoder.bin length/SHA-256 mismatch",
                        ));
                    }
                    let bin_sha = sha256_file(&stage.join("geocoder.bin"))?;
                    if bin_sha != patch.geocoder_bin_sha256 {
                        return Err(MapstoreError::new(
                            "patch target geocoder.bin length/SHA-256 mismatch",
                        ));
                    }
                    report_apply_progress(progress, 89);
                    (reused, fetched)
                } else {
                    let pack_bytes = fs::read(&pack_path)?;
                    let new_bin =
                        geocoder_pack::materialize_smgc_v1(&pack_bytes).map_err(|err| {
                            MapstoreError::new(format!("materialize geocoder.bin: {err}"))
                        })?;
                    drop(pack_bytes);
                    if new_bin.len() as u64 != patch.geocoder_bin_len
                        || sha256_bytes(&new_bin) != patch.geocoder_bin_sha256
                    {
                        return Err(MapstoreError::new(
                            "patch target geocoder.bin length/SHA-256 mismatch",
                        ));
                    }
                    let legacy_new_chunks = encode_geocoder_chunks(&new_bin).map_err(|err| {
                        MapstoreError::new(format!("chunk target geocoder: {err}"))
                    })?;
                    let legacy_matches = legacy_new_chunks.len() as u64
                        == patch.geocoder_chunks_count
                        && compute_chunk_component_root(
                            ComponentKind::Geocoder,
                            &legacy_new_chunks,
                        )? == patch.geocoder_root;
                    if !legacy_matches {
                        return Err(MapstoreError::new(
                            "patch target geocoder component root mismatch",
                        ));
                    }
                    let old_geocoder = fs::read(active_dir.join("geocoder.bin"))?;
                    let old_chunks = encode_geocoder_chunks(&old_geocoder).map_err(|err| {
                        MapstoreError::new(format!("chunk local geocoder: {err}"))
                    })?;
                    let (reused, fetched) = geocoder_chunk_reuse(&old_chunks, &legacy_new_chunks);
                    legacy_geocoder_bin = Some(new_bin);
                    (reused, fetched)
                }
            } else {
                let old_geocoder = fs::read(active_dir.join("geocoder.bin"))?;
                let old_geocoder_chunks = encode_geocoder_chunks(&old_geocoder)
                    .map_err(|err| MapstoreError::new(format!("chunk local geocoder: {err}")))?;
                let (new_geocoder_chunks, new_geocoder_bin) =
                    patch::apply_patch_to_geocoder_chunks(&old_geocoder_chunks, &patch).map_err(
                        |err| MapstoreError::new(format!("apply geocoder patch: {err}")),
                    )?;
                let (reused, fetched) =
                    geocoder_chunk_reuse(&old_geocoder_chunks, &new_geocoder_chunks);
                legacy_geocoder_bin = Some(new_geocoder_bin);
                (reused, fetched)
            };
            if let Some(bin) = &legacy_geocoder_bin {
                write_file(&stage.join("geocoder.bin"), bin)?;
            }
            syncs.start(&stage.join("geocoder.bin"));
            report_apply_progress(progress, 89);
            drop(legacy_geocoder_bin);
            let slot_geocoder_pack = slot_geocoder_pack_from_patch(&patch);

            report_apply_progress(progress, 90);
            let stage_mbtiles = stage.join("map.mbtiles");
            mbtiles::copy_mbtiles(&old_mbtiles, &stage_mbtiles)?;
            apply_patch_to_mbtiles(&stage_mbtiles, &patch)?;
            report_apply_progress(progress, 94);
            let (actual_digests, _, _) = mbtiles::verify_tiles(&stage_mbtiles)?;
            if actual_digests.len() as u64 != patch.tiles_count {
                return Err(MapstoreError::new(
                    "updated MBTiles tile count does not match patch target",
                ));
            }
            let tile_entries: Vec<(TileKey, [u8; 32])> = actual_digests
                .iter()
                .map(|(key, digest)| (*key, *digest))
                .collect();
            if compute_tile_component_root(&tile_entries)? != patch.tile_root {
                return Err(MapstoreError::new(
                    "updated MBTiles tile root does not match patch target",
                ));
            }
            report_apply_progress(progress, 97);
            progress(&UpdateProgress {
                stage: UpdateStage::Verifying,
                fetched_bytes: total_len,
                total_bytes: total_len,
            });
            let put_keys: Vec<TileKey> = if !patch.tile_patches.is_empty() {
                patch.tile_patches.iter().map(|tile| tile.key).collect()
            } else {
                patch.tile_puts.iter().map(|(key, _)| *key).collect()
            };
            let old_put_digests = mbtiles::tile_digests_for_keys(&old_mbtiles, &put_keys)?;
            let mut tiles_changed = 0u64;
            let mut tiles_added = 0u64;
            for key in &put_keys {
                match old_put_digests.get(key) {
                    Some(old_digest) if actual_digests.get(key) != Some(old_digest) => {
                        tiles_changed += 1;
                    }
                    Some(_) => {}
                    None => tiles_added += 1,
                }
            }
            let tiles_removed = patch.tile_deletes.len() as u64;
            let tiles_unchanged = patch
                .tiles_count
                .saturating_sub(tiles_changed + tiles_added);
            syncs.join()?;
            if !patch.metadata.is_empty() {
                write_file_synced(&stage.join("metadata.bin"), &patch.metadata)?;
            }
            write_slot_manifest(
                &stage,
                &patch.region,
                &patch.version,
                &patch.target_root,
                &patch.tile_root,
                &patch.router_root,
                &patch.geocoder_root,
                &patch.metadata,
                slot_geocoder_pack.as_ref(),
            )?;
            write_router_manifest_with_buckets(
                &stage,
                &patch.region,
                &patch.version,
                &patch.metadata,
                router_out.bucket_roots,
                &router_out.summary,
            )?;
            write_slot_summary(&stage.join("index.bin"), &slot_summary_from_patch(&patch))?;
            Ok(UpdateStats {
                up_to_date: false,
                target_version: patch.version.clone(),
                target_root: target_root_hex.clone(),
                slot: String::new(),
                changed_buckets: 0,
                tiles_changed,
                tiles_added,
                tiles_removed,
                tiles_unchanged,
                router_chunks_reused: router_reused,
                router_chunks_fetched: router_fetched,
                geocoder_chunks_reused: geocoder_reused,
                geocoder_chunks_fetched: geocoder_fetched,
                fetched_bytes: total_len,
                reused_bytes: 0,
            })
        })();
        let mut stats = match result {
            Ok(stats) => stats,
            Err(err) => {
                drop(syncs);
                cleanup_stage(&stage);
                return Err(err);
            }
        };
        progress(&UpdateProgress {
            stage: UpdateStage::Installing,
            fetched_bytes: stats.fetched_bytes,
            total_bytes: total_len,
        });
        let slot_name = match publish_stage(&self.root, &stage, &target_root_hex) {
            Ok(slot) => slot,
            Err(err) => {
                cleanup_stage(&stage);
                return Err(err);
            }
        };
        activate_slot(&self.root, &slot_name)?;
        if let Err(err) = gc_old_slots(&self.root) {
            log::warn!("mapstore GC failed after patch update: {err}");
        }
        stats.slot = slot_name;
        Ok(stats)
    }
}

fn patch_uses_geocoder_pack(patch: &patch::Patch) -> bool {
    patch.geocoder_pack_len != 0
        || patch.geocoder_pack_root != [0u8; 32]
        || patch.geocoder_pack_sha256 != [0u8; 32]
        || patch.geocoder_pack_index_sha256 != [0u8; 32]
        || !patch.geocoder_puts.is_empty()
        || !patch.geocoder_row_patches.is_empty()
        || !patch.geocoder_deletes.is_empty()
}

fn geocoder_chunk_reuse(old: &[ComponentChunk], new: &[ComponentChunk]) -> (u64, u64) {
    let old_keys: std::collections::HashSet<(u64, [u8; 32], u32, u8)> = old
        .iter()
        .map(|chunk| (chunk.id, chunk.sha256, chunk.raw_len, chunk.codec))
        .collect();
    let reused = new
        .iter()
        .filter(|chunk| old_keys.contains(&(chunk.id, chunk.sha256, chunk.raw_len, chunk.codec)))
        .count() as u64;
    (reused, new.len() as u64 - reused)
}

fn slot_geocoder_pack_from_patch(patch: &patch::Patch) -> Option<SlotGeocoderPack> {
    if !patch_uses_geocoder_pack(patch) {
        return None;
    }
    Some(SlotGeocoderPack {
        root: hex(&patch.geocoder_pack_root),
        sha256: hex(&patch.geocoder_pack_sha256),
        index_sha256: hex(&patch.geocoder_pack_index_sha256),
        len: patch.geocoder_pack_len,
        place_count: patch.geocoder_pack_counts.place,
        alias_count: patch.geocoder_pack_counts.alias,
        street_count: patch.geocoder_pack_counts.street,
        house_count: patch.geocoder_pack_counts.house,
    })
}

fn slot_summary_from_patch(patch: &patch::Patch) -> SlotSummary {
    SlotSummary {
        region: patch.region.clone(),
        version: patch.version.clone(),
        root: hex(&patch.target_root),
        tile_root: hex(&patch.tile_root),
        router_root: hex(&patch.router_root),
        geocoder_root: hex(&patch.geocoder_root),
        metadata_sha256: hex(&patch.metadata_sha256),
        router_records_root: hex(&patch.router_records_root),
        router_pack_sha256: hex(&patch.router_pack_sha256),
        geocoder_bin_len: patch.geocoder_bin_len,
        geocoder_bin_sha256: hex(&patch.geocoder_bin_sha256),
        geocoder_pack: slot_geocoder_pack_from_patch(patch),
        tiles_count: patch.tiles_count,
        router_chunks_count: patch.router_chunks_count,
        geocoder_chunks_count: patch.geocoder_chunks_count,
        router_chunk_id: patch.router_chunk_id,
        router_chunk_section: patch.router_chunk_section,
        router_chunk_ordinal: patch.router_chunk_ordinal,
        router_chunk_codec: patch.router_chunk_codec,
        router_counts: patch.target_counts.clone(),
    }
}

fn apply_patch_to_mbtiles(path: &Path, patch: &patch::Patch) -> Result<()> {
    let mut conn = Connection::open(path)?;
    conn.execute_batch("PRAGMA journal_mode = DELETE; PRAGMA synchronous = FULL;")?;
    let tx = conn.transaction()?;
    {
        let mut delete = tx.prepare(
            "DELETE FROM tiles WHERE zoom_level = ?1 AND tile_column = ?2 AND tile_row = ?3",
        )?;
        for key in &patch.tile_deletes {
            let removed = delete.execute(params![
                i64::from(key.z),
                i64::from(key.x),
                i64::from(key.y)
            ])?;
            if removed == 0 {
                return Err(MapstoreError::new(format!(
                    "patch deletes missing tile {}",
                    mbtiles::key_label(*key)
                )));
            }
        }
        let mut upsert = tx.prepare(
            "INSERT OR REPLACE INTO tiles (zoom_level, tile_column, tile_row, tile_data) \
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        if !patch.tile_patches.is_empty() {
            let mut select = tx.prepare(
                "SELECT tile_data FROM tiles WHERE zoom_level = ?1 AND tile_column = ?2 \
                 AND tile_row = ?3",
            )?;
            for tile in &patch.tile_patches {
                let old: Option<Vec<u8>> = select
                    .query_row(
                        params![
                            i64::from(tile.key.z),
                            i64::from(tile.key.x),
                            i64::from(tile.key.y)
                        ],
                        |row| row.get(0),
                    )
                    .optional()?;
                let data = tile.decode(old.as_deref()).map_err(|err| {
                    MapstoreError::new(format!(
                        "decode tile patch {}: {err}",
                        mbtiles::key_label(tile.key)
                    ))
                })?;
                upsert.execute(params![
                    i64::from(tile.key.z),
                    i64::from(tile.key.x),
                    i64::from(tile.key.y),
                    data.as_slice()
                ])?;
            }
        } else {
            for (key, data) in &patch.tile_puts {
                upsert.execute(params![
                    i64::from(key.z),
                    i64::from(key.x),
                    i64::from(key.y),
                    data.as_slice()
                ])?;
            }
        }
        tx.execute("DELETE FROM metadata", [])?;
        let mut metadata =
            tx.prepare("INSERT OR REPLACE INTO metadata (name, value) VALUES (?1, ?2)")?;
        for (name, value) in mbtiles::metadata_rows(&patch.metadata) {
            metadata.execute(params![name, value.as_deref()])?;
        }
    }
    tx.commit()?;
    drop(conn);
    File::open(path)?.sync_all()?;
    Ok(())
}

fn fetch_router_chunk(fetch: &mut Fetch<'_>, entry: &TargetChunkEntry) -> Result<Pack3Chunk> {
    let bytes = fetch.read(
        entry.data_offset,
        entry.data_len,
        MAX_CHUNK_STORED_LEN,
        "router chunk",
    )?;
    if sha256_bytes(&bytes) != entry.sha256 {
        return Err(MapstoreError::new(format!(
            "target router chunk {} SHA-256 mismatch",
            entry.id
        )));
    }
    Ok(Pack3Chunk {
        id: entry.id,
        bytes,
        raw_len: entry.raw_len,
        sha256: entry.sha256,
        section: entry.section,
        ordinal: entry.ordinal,
    })
}

fn write_router_pack(path: &Path, chunks: Vec<Pack3Chunk>) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    pack3::write_pack3_file(path, &chunks)
        .map_err(|err| MapstoreError::new(format!("write router pack: {err}")))?;
    File::open(path)?.sync_all()?;
    Ok(())
}

fn read_router_pack_records(path: &Path) -> Result<(Vec<RawRecord>, PackSummary)> {
    let bytes = fs::read(path)?;
    decode_router_pack_bytes(&bytes)
}

fn read_router_pack(path: &Path) -> Result<PackSummary> {
    let bytes = fs::read(path)?;
    if is_row_pack(&bytes) {
        row::verify_row_pack_summary(&bytes)
            .map_err(|err| MapstoreError::new(format!("decode row pack: {err}")))
    } else {
        read_router_pack_records(path).map(|(_, summary)| summary)
    }
}
