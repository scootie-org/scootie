use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use scootie_bus::broker::{self, Broker, Val};
use scootie_bus::client::Client;
use scootie_bus::settings::Schema;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_mapstore::ble::BleRangeReader;
use scootie_mapstore::ble::{map_field, Q_OTA_RANGE_MAP, Q_OTA_REQ_MAP, Q_UPDATE_MAP};
use scootie_mapstore::mbtiles::{read_tiles, verify_tiles};
use scootie_mapstore::range::{read_exact_at, RangeReader};
use scootie_mapstore::service::{MapService, ServiceOutcome};
use scootie_mapstore::slot::previous_slot;
use scootie_mapstore::Store;
use scootie_router_format::geocoder_pack;
use scootie_router_format::pack3::encode_pack3;
use scootie_router_format::patch::{self, Patch};
use scootie_router_format::row;
use scootie_router_format::scootiemap::{
    compute_chunk_component_root, compute_image_root_from_parts, compute_tile_component_root,
    encode_geocoder_chunks, read_index_file, read_index_from_file, write_scootiemap,
    ComponentChunk, ComponentKind, ImageBuilder, TileBlob, CODEC_RAW, CODEC_ZSTD,
};
use scootie_router_format::tiles::{tile_set_root, TileKey};
use scootie_router_format::{
    sha256, sort_records, GeometryRecord, NameRecord, Point, RawRecord, RecordCounts, RecordKind,
};
use std::collections::BTreeMap;

fn key(z: u8, x: u32, y: u32) -> TileKey {
    TileKey::new(z, x, y)
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = 0xEDB8_8320 ^ (crc >> 1);
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn smgc(strings: &[u8], houses: &[u8]) -> Vec<u8> {
    let places_off = 64 + strings.len();
    let aliases_off = places_off;
    let streets_off = aliases_off;
    let houses_off = streets_off;
    let mut payload = Vec::with_capacity(strings.len() + houses.len());
    payload.extend_from_slice(strings);
    payload.extend_from_slice(houses);
    let mut header = vec![0u8; 64];
    header[0..4].copy_from_slice(b"SMGC");
    header[4..8].copy_from_slice(&1u32.to_le_bytes());
    header[8..12].copy_from_slice(&0u32.to_le_bytes());
    header[12..16].copy_from_slice(&crc32_ieee(&payload).to_le_bytes());
    header[16..20].copy_from_slice(&0u32.to_le_bytes()); // places
    header[20..24].copy_from_slice(&0u32.to_le_bytes()); // aliases
    header[24..28].copy_from_slice(&0u32.to_le_bytes()); // streets
    header[28..32].copy_from_slice(&0u32.to_le_bytes()); // addresses
    header[32..36].copy_from_slice(&64u32.to_le_bytes());
    header[36..40].copy_from_slice(&(strings.len() as u32).to_le_bytes());
    header[40..44].copy_from_slice(&(places_off as u32).to_le_bytes());
    header[44..48].copy_from_slice(&(aliases_off as u32).to_le_bytes());
    header[48..52].copy_from_slice(&(streets_off as u32).to_le_bytes());
    header[52..56].copy_from_slice(&(houses_off as u32).to_le_bytes());
    header[56..60].copy_from_slice(&(houses.len() as u32).to_le_bytes());
    let mut out = header;
    out.extend_from_slice(&payload);
    out
}

fn pack_smgc(place: &str, street: &str) -> Vec<u8> {
    let place_norm = place.to_ascii_lowercase();
    let street_norm = street.to_ascii_lowercase();
    let mut strings = Vec::new();
    let place_off = strings.len() as u32;
    strings.extend_from_slice(place.as_bytes());
    let street_norm_off = strings.len() as u32;
    strings.extend_from_slice(street_norm.as_bytes());
    let street_disp_off = strings.len() as u32;
    strings.extend_from_slice(street.as_bytes());
    let alias_norm_off = strings.len() as u32;
    strings.extend_from_slice(place_norm.as_bytes());

    let pad_len = (4 - strings.len() % 4) % 4;
    let places_off = 64 + strings.len() as u32 + pad_len as u32;
    let aliases_off = places_off + 32;
    let streets_off = aliases_off + 16;
    let houses_off = streets_off + 36;
    let houses = [1u8, 1, b'1', 0, 0, 0, 0];

    let mut places = Vec::new();
    places.extend_from_slice(&place_off.to_le_bytes());
    places.extend_from_slice(&(place.len() as u16).to_le_bytes());
    places.push(8);
    places.push(0);
    places.extend_from_slice(&10u32.to_le_bytes());
    places.extend_from_slice(&1u32.to_le_bytes());
    places.extend_from_slice(&(52_520_000i32 as u32).to_le_bytes());
    places.extend_from_slice(&(13_400_000i32 as u32).to_le_bytes());
    places.extend_from_slice(&0u32.to_le_bytes());
    places.extend_from_slice(&1u32.to_le_bytes());

    let mut aliases = Vec::new();
    aliases.extend_from_slice(&alias_norm_off.to_le_bytes());
    aliases.extend_from_slice(&(place_norm.len() as u16).to_le_bytes());
    aliases.extend_from_slice(&(place.len() as u16).to_le_bytes());
    aliases.extend_from_slice(&place_off.to_le_bytes());
    aliases.extend_from_slice(&0u32.to_le_bytes());

    let mut streets = Vec::new();
    streets.extend_from_slice(&street_norm_off.to_le_bytes());
    streets.extend_from_slice(&(street_norm.len() as u16).to_le_bytes());
    streets.extend_from_slice(&(street.len() as u16).to_le_bytes());
    streets.extend_from_slice(&street_disp_off.to_le_bytes());
    streets.extend_from_slice(&alias_norm_off.to_le_bytes());
    streets.push(0);
    streets.push(0);
    streets.extend_from_slice(&0u16.to_le_bytes());
    streets.extend_from_slice(&(52_520_000i32 as u32).to_le_bytes());
    streets.extend_from_slice(&(13_400_000i32 as u32).to_le_bytes());
    streets.extend_from_slice(&0u32.to_le_bytes());
    streets.extend_from_slice(&7u32.to_le_bytes());

    let mut payload = Vec::new();
    payload.extend_from_slice(&strings);
    payload.resize(payload.len() + pad_len, 0);
    payload.extend_from_slice(&places);
    payload.extend_from_slice(&aliases);
    payload.extend_from_slice(&streets);
    payload.extend_from_slice(&houses);
    let crc = crc32_ieee(&payload);
    let mut out = Vec::new();
    out.extend_from_slice(b"SMGC");
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&64u32.to_le_bytes());
    out.extend_from_slice(&(strings.len() as u32).to_le_bytes());
    out.extend_from_slice(&places_off.to_le_bytes());
    out.extend_from_slice(&aliases_off.to_le_bytes());
    out.extend_from_slice(&streets_off.to_le_bytes());
    out.extend_from_slice(&houses_off.to_le_bytes());
    out.extend_from_slice(&(houses.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    assert_eq!(out.len(), 64);
    out.extend_from_slice(&payload);
    let pack = geocoder_pack::encode_smgc_v1_to_pack(&out).unwrap();
    geocoder_pack::materialize_smgc_v1(&pack).unwrap()
}

fn patterned(len: usize, seed: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut x = seed;
    for _ in 0..len {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        out.push((x >> 33) as u8);
    }
    out
}

fn large_geocoder(change_string_byte: Option<usize>) -> Vec<u8> {
    let mut strings = patterned(128 * 1024, 0x1234_5678_9abc_def0);
    let houses = patterned(64 * 1024, 0x0fed_cba9_8765_4321);
    if let Some(at) = change_string_byte {
        strings[at] ^= 0x5a;
    }
    smgc(&strings, &houses)
}

fn small_geocoder() -> Vec<u8> {
    smgc(b"Main Street\nSecond Road\n", b"")
}

fn records_for(name37: &str) -> Vec<RawRecord> {
    let mut records = Vec::new();
    for key in 1..=70u64 {
        let text = if key == 37 {
            name37.to_string()
        } else {
            format!("Road {key}")
        };
        records.push(NameRecord { text }.raw(key));
    }
    for key in 1..=5u64 {
        records.push(
            GeometryRecord {
                points: vec![
                    Point::new(520_000_000 + key as i32 * 10, 134_000_000),
                    Point::new(520_001_000, 134_001_000 + key as i32 * 10),
                ],
            }
            .raw(key),
        );
    }
    scootie_router_format::sort_records(&mut records);
    records
}

fn metadata(version: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "region": "bb",
        "version": version,
        "format": "scootiemap-v3",
        "geocoder": { "addresses": 42 },
        "config_hash": "cfg-hash",
        "input_hash": "in-hash"
    }))
    .unwrap()
}

fn build_container(
    path: &Path,
    version: &str,
    tiles: &[(TileKey, Vec<u8>)],
    records: &[RawRecord],
    geocoder: &[u8],
) -> scootie_router_format::scootiemap::ImageSummary {
    let mut sorted = records.to_vec();
    scootie_router_format::sort_records(&mut sorted);
    let encoded = encode_pack3(&sorted).unwrap();
    let router_chunks: Vec<ComponentChunk> = encoded
        .chunks
        .iter()
        .map(|chunk| ComponentChunk {
            id: chunk.id,
            bytes: chunk.bytes.clone(),
            raw_len: chunk.raw_len,
            sha256: chunk.sha256,
            codec: CODEC_ZSTD,
            section: chunk.section,
            ordinal: chunk.ordinal,
        })
        .collect();
    let builder = ImageBuilder {
        region: "bb".to_string(),
        version: version.to_string(),
        tiles: tiles
            .iter()
            .map(|(k, bytes)| TileBlob::new(*k, bytes.clone()))
            .collect(),
        router_chunks,
        geocoder_bin: geocoder.to_vec(),
        geocoder_pack: None,
        metadata: metadata(version),
    };
    write_scootiemap(path, &builder).unwrap()
}

fn build_row_pack_container(
    path: &Path,
    version: &str,
    tiles: &[(TileKey, Vec<u8>)],
    records: &[RawRecord],
    geocoder: &[u8],
) -> scootie_router_format::scootiemap::ImageSummary {
    let mut sorted = records.to_vec();
    sort_records(&mut sorted);
    let pack = row::encode_row_pack(&sorted).unwrap();
    let summary = row::row_pack_summary(&pack).unwrap();
    let raw_len = u32::try_from(pack.len()).unwrap();
    let chunk = ComponentChunk {
        id: 1,
        bytes: pack,
        raw_len,
        sha256: summary.file_sha256,
        codec: CODEC_RAW,
        section: 1,
        ordinal: 0,
    };
    let builder = ImageBuilder {
        region: "bb".to_string(),
        version: version.to_string(),
        tiles: tiles
            .iter()
            .map(|(key, bytes)| TileBlob::new(*key, bytes.clone()))
            .collect(),
        router_chunks: vec![chunk],
        geocoder_bin: geocoder.to_vec(),
        geocoder_pack: None,
        metadata: metadata(version),
    };
    write_scootiemap(path, &builder).unwrap()
}

fn build_rowgeo_container(
    path: &Path,
    version: &str,
    tiles: &[(TileKey, Vec<u8>)],
    records: &[RawRecord],
    geocoder: &[u8],
) -> scootie_router_format::scootiemap::ImageSummary {
    let mut sorted = records.to_vec();
    sort_records(&mut sorted);
    let pack = row::encode_row_pack(&sorted).unwrap();
    let summary = row::row_pack_summary(&pack).unwrap();
    let raw_len = u32::try_from(pack.len()).unwrap();
    let chunk = ComponentChunk {
        id: 1,
        bytes: pack,
        raw_len,
        sha256: summary.file_sha256,
        codec: CODEC_RAW,
        section: 1,
        ordinal: 0,
    };
    let geocoder_pack = geocoder_pack::encode_smgc_v1_to_pack(geocoder).unwrap();
    let builder = ImageBuilder {
        region: "bb".to_string(),
        version: version.to_string(),
        tiles: tiles
            .iter()
            .map(|(key, bytes)| TileBlob::new(*key, bytes.clone()))
            .collect(),
        router_chunks: vec![chunk],
        geocoder_bin: Vec::new(),
        geocoder_pack: Some(geocoder_pack),
        metadata: metadata(version),
    };
    write_scootiemap(path, &builder).unwrap()
}

#[allow(clippy::too_many_arguments)]
fn build_patch_between(
    old_root: [u8; 32],
    old_records: &[RawRecord],
    old_tiles: &[(TileKey, Vec<u8>)],
    old_geocoder: &[u8],
    new_records: &[RawRecord],
    new_tiles: &[(TileKey, Vec<u8>)],
    new_geocoder: &[u8],
    new_metadata: &[u8],
    region: &str,
    version: &str,
) -> Patch {
    let mut old_sorted = old_records.to_vec();
    sort_records(&mut old_sorted);
    let mut new_sorted = new_records.to_vec();
    sort_records(&mut new_sorted);
    let mut patch = patch::diff_patch(&old_sorted, &new_sorted, region, version).unwrap();
    patch.source_root = Some(old_root);

    let target_pack = row::encode_row_pack(&new_sorted).unwrap();
    let target_summary = row::row_pack_summary(&target_pack).unwrap();
    patch.router_records_root = target_summary.root_hash;
    patch.router_pack_sha256 = target_summary.file_sha256;
    patch.target_counts = target_summary.counts.clone();
    let raw_len = u32::try_from(target_pack.len()).unwrap();
    let router_chunk = ComponentChunk {
        id: patch.router_chunk_id,
        bytes: target_pack,
        raw_len,
        sha256: target_summary.file_sha256,
        codec: CODEC_RAW,
        section: patch.router_chunk_section,
        ordinal: patch.router_chunk_ordinal,
    };
    patch.router_root =
        compute_chunk_component_root(ComponentKind::Router, std::slice::from_ref(&router_chunk))
            .unwrap();

    let old_digests: BTreeMap<TileKey, [u8; 32]> = old_tiles
        .iter()
        .map(|(key, bytes)| (*key, sha256(bytes)))
        .collect();
    let new_digests: BTreeMap<TileKey, [u8; 32]> = new_tiles
        .iter()
        .map(|(key, bytes)| (*key, sha256(bytes)))
        .collect();
    patch.tile_puts = new_tiles
        .iter()
        .filter(|(key, bytes)| old_digests.get(key) != Some(&sha256(bytes)))
        .map(|(key, bytes)| (*key, bytes.clone()))
        .collect();
    patch.tile_deletes = old_digests
        .keys()
        .filter(|key| !new_digests.contains_key(*key))
        .copied()
        .collect();
    patch.tiles_count = new_digests.len() as u64;
    let tile_entries: Vec<(TileKey, [u8; 32])> = new_digests
        .iter()
        .map(|(key, digest)| (*key, *digest))
        .collect();
    patch.tile_root = compute_tile_component_root(&tile_entries).unwrap();

    let old_pack = geocoder_pack::encode_smgc_v1_to_pack(old_geocoder).unwrap();
    let new_pack = geocoder_pack::encode_smgc_v1_to_pack(new_geocoder).unwrap();
    patch::populate_geocoder_pack_patch(&mut patch, &old_pack, &new_pack).unwrap();
    let new_chunks = encode_geocoder_chunks(new_geocoder).unwrap();
    patch.geocoder_chunks_count = new_chunks.len() as u64;
    patch.geocoder_bin_len = new_geocoder.len() as u64;
    patch.geocoder_bin_sha256 = sha256(new_geocoder);
    patch.geocoder_root =
        compute_chunk_component_root(ComponentKind::Geocoder, &new_chunks).unwrap();

    patch.metadata = new_metadata.to_vec();
    patch.metadata_sha256 = sha256(new_metadata);
    patch.target_root = compute_image_root_from_parts(
        &patch.tile_root,
        &patch.router_root,
        &patch.geocoder_root,
        &patch.metadata_sha256,
        region,
        version,
    )
    .unwrap();
    patch
}

fn encode_compact_patch(patch: &Patch, target_records: &[RawRecord]) -> Vec<u8> {
    let mut sorted = target_records.to_vec();
    sort_records(&mut sorted);
    let ctx = row::RowRefContext::from_records(&sorted);
    patch::encode_patch_with_context(patch, &ctx).unwrap()
}

fn encode_v4_patch(
    patch: &Patch,
    target_records: &[RawRecord],
    old_tiles: &[(TileKey, Vec<u8>)],
    old_geocoder: &[u8],
) -> Vec<u8> {
    let mut sorted = target_records.to_vec();
    sort_records(&mut sorted);
    let ctx = row::RowRefContext::from_records(&sorted);
    let needed: HashSet<TileKey> = patch.tile_puts.iter().map(|(key, _)| *key).collect();
    let old_tiles_map: BTreeMap<TileKey, Vec<u8>> = old_tiles
        .iter()
        .filter(|(key, _)| needed.contains(key))
        .map(|(key, bytes)| (*key, bytes.clone()))
        .collect();
    let old_pack = geocoder_pack::encode_smgc_v1_to_pack(old_geocoder).unwrap();
    let opts = patch::PatchV4Options {
        old_tiles: Some(&old_tiles_map),
        old_geocoder_pack: Some(&old_pack),
        geocoder_xor: true,
        ..Default::default()
    };
    patch::encode_patch_v4_with_options(patch, Some(&ctx), &opts).unwrap()
}

fn encode_v5_patch(
    patch: &Patch,
    target_records: &[RawRecord],
    old_records: &[RawRecord],
    old_tiles: &[(TileKey, Vec<u8>)],
    old_geocoder: &[u8],
) -> Vec<u8> {
    let mut sorted = target_records.to_vec();
    sort_records(&mut sorted);
    let ctx = row::RowRefContext::from_records(&sorted);
    let needed: HashSet<TileKey> = patch.tile_puts.iter().map(|(key, _)| *key).collect();
    let old_tiles_map: BTreeMap<TileKey, Vec<u8>> = old_tiles
        .iter()
        .filter(|(key, _)| needed.contains(key))
        .map(|(key, bytes)| (*key, bytes.clone()))
        .collect();
    let old_pack = geocoder_pack::encode_smgc_v1_to_pack(old_geocoder).unwrap();
    let mut old_sorted = old_records.to_vec();
    sort_records(&mut old_sorted);
    let old_router_pack = row::encode_row_pack(&old_sorted).unwrap();
    let opts = patch::PatchV4Options {
        old_tiles: Some(&old_tiles_map),
        old_geocoder_pack: Some(&old_pack),
        geocoder_xor: true,
        old_router_pack: Some(&old_router_pack),
        router_xor: true,
    };
    patch::encode_patch_v5_with_options(patch, Some(&ctx), &opts).unwrap()
}

fn patch_header_u32(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn patch_header_u64(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}

fn convert_to_legacy_chunk_patch(patch: &mut Patch, old_geocoder: &[u8], new_geocoder: &[u8]) {
    let old_chunks = encode_geocoder_chunks(old_geocoder).unwrap();
    let new_chunks = encode_geocoder_chunks(new_geocoder).unwrap();
    patch.geocoder_pack_root = [0u8; 32];
    patch.geocoder_pack_sha256 = [0u8; 32];
    patch.geocoder_pack_index_sha256 = [0u8; 32];
    patch.geocoder_pack_len = 0;
    patch.geocoder_pack_counts = Default::default();
    patch.geocoder_puts.clear();
    patch.geocoder_deletes.clear();
    let old_map: BTreeMap<(u8, u32), &ComponentChunk> = old_chunks
        .iter()
        .map(|chunk| ((chunk.section, chunk.ordinal), chunk))
        .collect();
    let new_map: BTreeMap<(u8, u32), &ComponentChunk> = new_chunks
        .iter()
        .map(|chunk| ((chunk.section, chunk.ordinal), chunk))
        .collect();
    patch.geocoder_put_chunks = new_chunks
        .iter()
        .filter(|chunk| {
            old_map
                .get(&(chunk.section, chunk.ordinal))
                .map(|old| {
                    old.sha256 != chunk.sha256
                        || old.raw_len != chunk.raw_len
                        || old.codec != chunk.codec
                })
                .unwrap_or(true)
        })
        .cloned()
        .collect();
    patch.geocoder_delete_chunks = old_chunks
        .iter()
        .filter(|chunk| !new_map.contains_key(&(chunk.section, chunk.ordinal)))
        .map(|chunk| (chunk.section, chunk.ordinal))
        .collect();
}

fn tiles_a() -> Vec<(TileKey, Vec<u8>)> {
    vec![
        (key(1, 1, 1), b"tile-a-unchanged".to_vec()),
        (key(2, 2, 2), b"tile-b-old".to_vec()),
        (key(3, 3, 3), b"tile-c-removed".to_vec()),
        (key(2, 7, 7), b"tile-d-unchanged".to_vec()),
    ]
}

fn tiles_c() -> Vec<(TileKey, Vec<u8>)> {
    vec![
        (key(1, 1, 1), b"tile-a-unchanged".to_vec()),
        (key(2, 2, 2), b"tile-b-new-content".to_vec()),
        (key(4, 4, 4), b"tile-e-added".to_vec()),
        (key(2, 7, 7), b"tile-d-unchanged".to_vec()),
    ]
}

fn tiles_v4_old() -> Vec<(TileKey, Vec<u8>)> {
    vec![
        (key(1, 1, 1), b"unchanged-tile".to_vec()),
        (
            key(6, 1, 1),
            b"old road tile repeated repeated repeated road ".repeat(80),
        ),
        (key(6, 1, 2), b"old".to_vec()),
        (key(6, 1, 5), b"removed tile payload".repeat(20)),
    ]
}

fn tiles_v4_new() -> Vec<(TileKey, Vec<u8>)> {
    vec![
        (key(1, 1, 1), b"unchanged-tile".to_vec()),
        (
            key(6, 1, 1),
            b"new road tile repeated repeated repeated road ".repeat(80),
        ),
        (key(6, 1, 2), b"new".to_vec()),
        (
            key(6, 1, 3),
            b"added road tile repeated repeated repeated road ".repeat(80),
        ),
        (key(6, 1, 4), b"xy".to_vec()),
    ]
}

fn fresh_active(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().join("active")
}

fn read_slot_json(store: &Store) -> serde_json::Value {
    let text = std::fs::read_to_string(store.active_dir().join("manifest.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn read_slot_summary_json(slot_dir: &Path) -> serde_json::Value {
    let bytes = std::fs::read(slot_dir.join("index.bin")).unwrap();
    assert!(bytes.starts_with(b"SCSLOT01"));
    serde_json::from_slice(&bytes[8..]).unwrap()
}

fn range_overlaps(log: &[Option<(u64, u64)>], offset: u64, len: u64) -> bool {
    let end = offset + len;
    log.iter().any(|entry| match entry {
        Some((start, range_end)) => *start < end && offset <= *range_end,
        None => false,
    })
}

type RequestRange = Option<(u64, u64)>;
type RequestLog = Arc<Mutex<Vec<RequestRange>>>;

struct RangeServer {
    url: String,
    log: RequestLog,
}

impl RangeServer {
    fn spawn(path: &Path, ignore_range: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let path = path.to_path_buf();
        let log: RequestLog = Arc::new(Mutex::new(Vec::new()));
        let log_thread = log.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let path = path.clone();
                let log = log_thread.clone();
                thread::spawn(move || {
                    let mut request = Vec::new();
                    let mut buf = [0u8; 1024];
                    loop {
                        let n = stream.read(&mut buf).unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        request.extend_from_slice(&buf[..n]);
                        if request.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let text = String::from_utf8_lossy(&request);
                    let range = text.lines().find_map(|line| {
                        line.strip_prefix("Range: ")
                            .or_else(|| line.strip_prefix("range: "))
                            .map(str::to_string)
                    });
                    let body = std::fs::read(&path).unwrap_or_default();
                    let total = body.len() as u64;
                    let parsed_range = range.as_deref().and_then(|spec| {
                        let spec = spec.strip_prefix("bytes=")?;
                        let (s, e) = spec.split_once('-')?;
                        Some((s.parse::<u64>().ok()?, e.parse::<u64>().ok()?))
                    });
                    log.lock().unwrap().push(parsed_range);
                    let (status, start, end) = if ignore_range {
                        ("200 OK", 0u64, total.saturating_sub(1))
                    } else if let Some((s, e)) = parsed_range {
                        ("206 Partial Content", s, e.min(total.saturating_sub(1)))
                    } else {
                        ("200 OK", 0u64, total.saturating_sub(1))
                    };
                    let slice = if total == 0 || start >= total {
                        &[][..]
                    } else {
                        &body[start as usize..=(end as usize)]
                    };
                    let header = if status.starts_with("206") {
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                            slice.len()
                        )
                    } else {
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                            slice.len()
                        )
                    };
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(slice);
                    let _ = stream.flush();
                });
            }
        });
        Self {
            url: format!("http://{addr}/map.scootiemap"),
            log,
        }
    }

    fn ranges(&self) -> Vec<RequestRange> {
        self.log.lock().unwrap().clone()
    }
}

#[test]
fn install_materializes_active_slot_and_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let records_a = records_for("Road 37");
    let geocoder_a = small_geocoder();
    let summary_a = build_container(&container_a, "v-a", &tiles_a(), &records_a, &geocoder_a);

    let store = Store::new(&active);
    assert!(store.status().unwrap().is_none());
    let outcome = store.install(&container_a).unwrap();
    assert!(!outcome.up_to_date);
    assert_eq!(outcome.version, "v-a");
    assert_eq!(
        outcome.root_hex,
        scootie_router_format::hex(&summary_a.root)
    );
    assert!(outcome.slot.starts_with("slot-"));
    assert!(outcome.previous.is_none());

    let status = store.status().unwrap().unwrap();
    assert_eq!(status.slot, outcome.slot);
    assert_eq!(status.region, "bb");
    assert_eq!(status.version, "v-a");
    assert_eq!(status.root, outcome.root_hex);

    let slot_dir = active.join(&outcome.slot);
    for rel in [
        "map.mbtiles",
        "router/base.pack",
        "router/manifest.json",
        "geocoder.bin",
        "manifest.json",
        "index.bin",
    ] {
        assert!(slot_dir.join(rel).is_file(), "missing {rel}");
    }
    let read_tiles_now = read_tiles(&slot_dir.join("map.mbtiles")).unwrap();
    let mut expected_tiles = tiles_a();
    expected_tiles.sort_by_key(|(k, _)| *k);
    assert_eq!(read_tiles_now, expected_tiles);
    assert_eq!(
        std::fs::read(slot_dir.join("geocoder.bin")).unwrap(),
        geocoder_a
    );

    let manifest = read_slot_json(&store);
    assert_eq!(manifest["region"], "bb");
    assert_eq!(manifest["version"], "v-a");
    assert_eq!(manifest["root"], outcome.root_hex);
    assert_eq!(manifest["geocoder"]["addresses"], 42);

    let router_manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(slot_dir.join("router/manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        router_manifest["root_hash"],
        scootie_router_format::hex(&scootie_router_format::root_hash(&records_a).unwrap())
    );
    assert_eq!(
        router_manifest["counts"],
        serde_json::to_value(RecordCounts::from_records(&records_a)).unwrap()
    );
    assert!(router_manifest["base_sha256"]
        .as_str()
        .is_some_and(|v| v.len() == 64));

    let index = read_index_file(&slot_dir.join("index.bin")).unwrap();
    assert_eq!(index.header.index_root, summary_a.root);

    // Idempotent install of the same container.
    let again = store.install(&container_a).unwrap();
    assert!(again.up_to_date);
    assert_eq!(again.slot, outcome.slot);
    assert_eq!(again.root_hex, outcome.root_hex);
}

#[test]
fn update_local_file_from_a_to_c_and_noop() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let container_c = dir.path().join("c.scootiemap");
    let records_a = records_for("Road 37");
    let records_c = records_for("North Avenue 37");
    let geocoder = small_geocoder();
    build_container(&container_a, "v-a", &tiles_a(), &records_a, &geocoder);
    let summary_c = build_container(&container_c, "v-c", &tiles_c(), &records_c, &geocoder);

    let store = Store::new(&active);
    let installed = store.install(&container_a).unwrap();
    let stats = store.update(container_c.to_str().unwrap()).unwrap();
    assert!(!stats.up_to_date);
    assert_eq!(stats.target_version, "v-c");
    assert_eq!(
        stats.target_root,
        scootie_router_format::hex(&summary_c.root)
    );
    assert!(stats.changed_buckets > 0);
    assert_eq!(stats.tiles_changed, 1);
    assert_eq!(stats.tiles_added, 1);
    assert_eq!(stats.tiles_removed, 1);
    assert_eq!(stats.tiles_unchanged, 2);
    assert!(stats.router_chunks_reused > 0);
    assert!(stats.router_chunks_fetched >= 1);
    assert_eq!(stats.geocoder_chunks_fetched, 0);
    assert!(stats.geocoder_chunks_reused > 0);
    assert!(stats.reused_bytes > 0);
    assert_ne!(stats.slot, installed.slot);

    let status = store.status().unwrap().unwrap();
    assert_eq!(status.version, "v-c");
    assert_eq!(status.slot, stats.slot);
    assert_eq!(
        previous_slot(&active).as_deref(),
        Some(installed.slot.as_str())
    );
    assert!(active.join(&installed.slot).exists());

    let mut expected_tiles = tiles_c();
    expected_tiles.sort_by_key(|(k, _)| *k);
    assert_eq!(
        read_tiles(&active.join("current/map.mbtiles")).unwrap(),
        expected_tiles
    );
    assert_eq!(
        std::fs::read(active.join("current/geocoder.bin")).unwrap(),
        geocoder
    );
    let (_, root, _) = verify_tiles(&active.join("current/map.mbtiles")).unwrap();
    let expected_map: HashMap<_, _> = tiles_c()
        .into_iter()
        .map(|(k, bytes)| (k, scootie_router_format::sha256(&bytes)))
        .collect();
    let mut expected_tile_digests = std::collections::BTreeMap::new();
    for (k, digest) in expected_map {
        expected_tile_digests.insert(k, digest);
    }
    assert_eq!(root, tile_set_root(&expected_tile_digests));

    let router_manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(active.join("current/router/manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        router_manifest["root_hash"],
        scootie_router_format::hex(&scootie_router_format::root_hash(&records_c).unwrap())
    );
    let manifest = read_slot_json(&store);
    assert_eq!(manifest["version"], "v-c");
    assert_eq!(manifest["root"], stats.target_root);

    // Up-to-date update reads only the target header.
    let again = store.update(container_c.to_str().unwrap()).unwrap();
    assert!(again.up_to_date);
    assert_eq!(again.target_version, "v-c");
    assert_eq!(again.changed_buckets, 0);
    assert_eq!(again.slot, stats.slot);
    assert_eq!(again.target_root, stats.target_root);
    assert!(again.fetched_bytes > 0);
    assert!(again.fetched_bytes < std::fs::metadata(&container_c).unwrap().len());

    // GC keeps current and previous; install a third target to drop the first.
    let container_d = dir.path().join("d.scootiemap");
    let mut tiles_d = tiles_c();
    tiles_d[0].1 = b"tile-a-third".to_vec();
    build_container(&container_d, "v-d", &tiles_d, &records_c, &geocoder);
    let stats_d = store.update(container_d.to_str().unwrap()).unwrap();
    assert!(!stats_d.up_to_date);
    assert_ne!(stats_d.slot, stats.slot);
    assert_eq!(previous_slot(&active).as_deref(), Some(stats.slot.as_str()));
    assert!(!active.join(&installed.slot).exists());
}

#[test]
fn http_range_update_fetches_only_changed_content() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let container_c = dir.path().join("c.scootiemap");
    let records_a = records_for("Road 37");
    let records_c = records_for("North Avenue 37");
    let geocoder = large_geocoder(Some(20 * 1024));
    build_container(&container_a, "v-a", &tiles_a(), &records_a, &geocoder);
    let summary_c = build_container(&container_c, "v-c", &tiles_c(), &records_c, &geocoder);

    let store = Store::new(&active);
    store.install(&container_a).unwrap();

    let target_index = read_index_from_file(&container_c).unwrap();
    let local_index = read_index_from_file(&container_a).unwrap();

    let server = RangeServer::spawn(&container_c, false);
    let stats = store.update(&server.url).unwrap();
    assert!(!stats.up_to_date);
    assert_eq!(
        stats.target_root,
        scootie_router_format::hex(&summary_c.root)
    );
    assert_eq!(stats.geocoder_chunks_fetched, 0);
    assert!(stats.geocoder_chunks_reused > 0);

    let log = server.ranges();
    // Unchanged tiles must never be fetched.
    for table in &local_index.buckets[0] {
        for entry in &table.entries {
            let scootie_router_format::scootiemap::IndexEntry::Tile {
                key: tile_key,
                sha256,
                ..
            } = entry
            else {
                panic!("non-tile entry");
            };
            let matching = target_index.buckets[0]
                .iter()
                .flat_map(|t| &t.entries)
                .find(|target| match target {
                    scootie_router_format::scootiemap::IndexEntry::Tile {
                        key,
                        sha256: target_sha,
                        ..
                    } => key == tile_key && target_sha == sha256,
                    _ => false,
                });
            if let Some(scootie_router_format::scootiemap::IndexEntry::Tile {
                data_offset,
                data_len,
                ..
            }) = matching
            {
                assert!(
                    !range_overlaps(&log, *data_offset, *data_len),
                    "unchanged tile {:?} range was fetched",
                    tile_key
                );
            }
        }
    }
    // Unchanged router chunks must not be fetched.
    let encoded_a = encode_pack3(&records_a).unwrap();
    let local_router: HashSet<(u64, [u8; 32])> = encoded_a
        .chunks
        .iter()
        .map(|chunk| (chunk.id, chunk.sha256))
        .collect();
    for table in &target_index.buckets[1] {
        for entry in &table.entries {
            let scootie_router_format::scootiemap::IndexEntry::Chunk {
                id,
                data_offset,
                data_len,
                sha256,
                ..
            } = entry
            else {
                panic!("non-chunk entry");
            };
            if local_router.contains(&(*id, *sha256)) {
                assert!(
                    !range_overlaps(&log, *data_offset, *data_len),
                    "unchanged router chunk {id} was fetched"
                );
            }
        }
    }
    // Unchanged geocoder chunks must not be fetched.
    let local_geocoder_chunks: HashSet<(u64, [u8; 32])> = encode_geocoder_chunks(&geocoder)
        .unwrap()
        .into_iter()
        .map(|chunk| (chunk.id, chunk.sha256))
        .collect();
    for table in &target_index.buckets[2] {
        for entry in &table.entries {
            let scootie_router_format::scootiemap::IndexEntry::Chunk {
                id,
                data_offset,
                data_len,
                sha256,
                ..
            } = entry
            else {
                panic!("non-chunk entry");
            };
            if local_geocoder_chunks.contains(&(*id, *sha256)) {
                assert!(
                    !range_overlaps(&log, *data_offset, *data_len),
                    "unchanged geocoder chunk {id} was fetched"
                );
            }
        }
    }

    let mut expected_tiles = tiles_c();
    expected_tiles.sort_by_key(|(k, _)| *k);
    assert_eq!(
        read_tiles(&active.join("current/map.mbtiles")).unwrap(),
        expected_tiles
    );
    assert_eq!(
        std::fs::read(active.join("current/geocoder.bin")).unwrap(),
        geocoder
    );
}

#[test]
fn http_200_fallback_still_updates() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let container_c = dir.path().join("c.scootiemap");
    let records_a = records_for("Road 37");
    let records_c = records_for("North Avenue 37");
    let geocoder = small_geocoder();
    build_container(&container_a, "v-a", &tiles_a(), &records_a, &geocoder);
    build_container(&container_c, "v-c", &tiles_c(), &records_c, &geocoder);
    let store = Store::new(&active);
    store.install(&container_a).unwrap();
    let server = RangeServer::spawn(&container_c, true);
    let stats = store.update(&server.url).unwrap();
    assert!(!stats.up_to_date);
    assert_eq!(stats.target_version, "v-c");
    let mut expected_tiles = tiles_c();
    expected_tiles.sort_by_key(|(k, _)| *k);
    assert_eq!(
        read_tiles(&active.join("current/map.mbtiles")).unwrap(),
        expected_tiles
    );
}

#[test]
fn geocoder_chunks_reuse_and_reconstruct_exact_target() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let container_c = dir.path().join("c.scootiemap");
    let records = records_for("Road 37");
    let geocoder_a = large_geocoder(None);
    let geocoder_c = large_geocoder(Some(80 * 1024));
    build_container(&container_a, "v-a", &tiles_a(), &records, &geocoder_a);
    let summary_c = build_container(&container_c, "v-c", &tiles_c(), &records, &geocoder_c);
    let store = Store::new(&active);
    store.install(&container_a).unwrap();

    let target_index = read_index_from_file(&container_c).unwrap();
    let local_geocoder: HashMap<(u64, [u8; 32]), usize> = encode_geocoder_chunks(&geocoder_a)
        .unwrap()
        .into_iter()
        .map(|chunk| ((chunk.id, chunk.sha256), chunk.bytes.len()))
        .collect();
    let mut expected_reused = 0u64;
    for table in &target_index.buckets[2] {
        for entry in &table.entries {
            let scootie_router_format::scootiemap::IndexEntry::Chunk { id, sha256, .. } = entry
            else {
                panic!("non-chunk entry");
            };
            if local_geocoder.contains_key(&(*id, *sha256)) {
                expected_reused += 1;
            }
        }
    }
    assert!(expected_reused > 0);
    assert!(
        expected_reused
            < target_index.buckets[2]
                .iter()
                .map(|t| t.entries.len() as u64)
                .sum::<u64>()
    );

    let server = RangeServer::spawn(&container_c, false);
    let stats = store.update(&server.url).unwrap();
    assert_eq!(
        stats.target_root,
        scootie_router_format::hex(&summary_c.root)
    );
    assert_eq!(stats.geocoder_chunks_reused, expected_reused);
    assert_eq!(
        stats.geocoder_chunks_fetched,
        target_index.buckets[2]
            .iter()
            .map(|t| t.entries.len() as u64)
            .sum::<u64>()
            - expected_reused
    );
    assert_eq!(
        std::fs::read(active.join("current/geocoder.bin")).unwrap(),
        geocoder_c
    );

    let log = server.ranges();
    for table in &target_index.buckets[2] {
        for entry in &table.entries {
            let scootie_router_format::scootiemap::IndexEntry::Chunk {
                id,
                data_offset,
                data_len,
                sha256,
                ..
            } = entry
            else {
                panic!("non-chunk entry");
            };
            if local_geocoder.contains_key(&(*id, *sha256)) {
                assert!(!range_overlaps(&log, *data_offset, *data_len));
            }
        }
    }
}

#[test]
fn corrupted_targets_are_rejected_without_touching_current() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let container_c = dir.path().join("c.scootiemap");
    let records_a = records_for("Road 37");
    let records_c = records_for("North Avenue 37");
    let geocoder = small_geocoder();
    build_container(&container_a, "v-a", &tiles_a(), &records_a, &geocoder);
    build_container(&container_c, "v-c", &tiles_c(), &records_c, &geocoder);

    let store = Store::new(&active);
    let installed = store.install(&container_a).unwrap();
    let active_dir = active.join(&installed.slot);
    let mbtiles_before = std::fs::read(active_dir.join("map.mbtiles")).unwrap();
    let geocoder_before = std::fs::read(active_dir.join("geocoder.bin")).unwrap();
    let original_c = std::fs::read(&container_c).unwrap();
    let target_index = read_index_from_file(&container_c).unwrap();

    let assert_intact = |label: &str| {
        let status = store.status().unwrap().unwrap();
        assert_eq!(status.slot, installed.slot, "{label}");
        assert_eq!(status.version, "v-a", "{label}");
        assert_eq!(
            std::fs::read(active.join(&installed.slot).join("map.mbtiles")).unwrap(),
            mbtiles_before,
            "{label}"
        );
        assert_eq!(
            std::fs::read(active.join(&installed.slot).join("geocoder.bin")).unwrap(),
            geocoder_before,
            "{label}"
        );
    };

    // Header corruption.
    let mut bad = original_c.clone();
    bad[0] ^= 0xff;
    let path = dir.path().join("bad-header.scootiemap");
    std::fs::write(&path, &bad).unwrap();
    assert!(store.update(path.to_str().unwrap()).is_err());
    assert_intact("header");

    // Truncated target.
    let path = dir.path().join("truncated.scootiemap");
    std::fs::write(&path, &original_c[..original_c.len() - 64]).unwrap();
    assert!(store.update(path.to_str().unwrap()).is_err());
    assert_intact("truncated");

    // Tile payload corruption (changed/added tile).
    let added = target_index.buckets[0]
        .iter()
        .flat_map(|t| &t.entries)
        .find_map(|entry| match entry {
            scootie_router_format::scootiemap::IndexEntry::Tile {
                key: tile_key,
                data_offset,
                data_len,
                ..
            } if *tile_key == key(4, 4, 4) => Some((*data_offset, *data_len)),
            _ => None,
        })
        .unwrap();
    let mut bad = original_c.clone();
    bad[added.0 as usize] ^= 0x01;
    let path = dir.path().join("bad-tile.scootiemap");
    std::fs::write(&path, &bad).unwrap();
    assert!(store.update(path.to_str().unwrap()).is_err());
    assert_intact("tile");

    // Bucket table corruption.
    let desc = target_index
        .header
        .buckets
        .iter()
        .flatten()
        .find(|desc| desc.compressed_len > 0)
        .unwrap();
    let mut bad = original_c.clone();
    bad[desc.offset as usize] ^= 0x40;
    let path = dir.path().join("bad-bucket.scootiemap");
    std::fs::write(&path, &bad).unwrap();
    assert!(store.update(path.to_str().unwrap()).is_err());
    assert_intact("bucket");

    // Router chunk corruption (choose a changed chunk that the update fetches).
    let local_router_chunks: HashSet<(u64, [u8; 32])> = encode_pack3(&records_a)
        .unwrap()
        .chunks
        .iter()
        .map(|chunk| (chunk.id, chunk.sha256))
        .collect();
    let router_entry = target_index.buckets[1]
        .iter()
        .flat_map(|t| &t.entries)
        .find_map(|entry| match entry {
            scootie_router_format::scootiemap::IndexEntry::Chunk {
                id,
                data_offset,
                data_len,
                sha256,
                ..
            } if !local_router_chunks.contains(&(*id, *sha256)) => Some((*data_offset, *data_len)),
            _ => None,
        })
        .unwrap();
    let mut bad = original_c.clone();
    bad[router_entry.0 as usize] ^= 0x02;
    let path = dir.path().join("bad-router.scootiemap");
    std::fs::write(&path, &bad).unwrap();
    assert!(store.update(path.to_str().unwrap()).is_err());
    assert_intact("router");

    // Metadata corruption.
    let meta_offset = target_index.header.metadata_offset as usize;
    if target_index.header.metadata_len > 0 {
        let mut bad = original_c.clone();
        bad[meta_offset] ^= 0x20;
        let path = dir.path().join("bad-metadata.scootiemap");
        std::fs::write(&path, &bad).unwrap();
        assert!(store.update(path.to_str().unwrap()).is_err());
        assert_intact("metadata");
    }
}

#[test]
fn interrupted_temps_ignored_and_rollback_validates() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let container_c = dir.path().join("c.scootiemap");
    let records_a = records_for("Road 37");
    let records_c = records_for("North Avenue 37");
    let geocoder = small_geocoder();
    build_container(&container_a, "v-a", &tiles_a(), &records_a, &geocoder);
    build_container(&container_c, "v-c", &tiles_c(), &records_c, &geocoder);

    let store = Store::new(&active);
    let installed = store.install(&container_a).unwrap();
    std::fs::create_dir_all(active.join(".stage-999-0")).unwrap();
    std::fs::write(active.join(".stage-999-0/junk"), b"partial").unwrap();
    std::fs::create_dir_all(active.join("slot-orphan")).unwrap();
    std::fs::write(active.join("slot-orphan/junk"), b"orphan").unwrap();
    let status = store.status().unwrap().unwrap();
    assert_eq!(status.slot, installed.slot);

    let stats = store.update(container_c.to_str().unwrap()).unwrap();
    assert!(!stats.up_to_date);
    assert_eq!(store.status().unwrap().unwrap().slot, stats.slot);
    assert!(!active.join("slot-orphan").exists());
    assert_eq!(
        previous_slot(&active).as_deref(),
        Some(installed.slot.as_str())
    );

    let rolled = store.rollback().unwrap();
    assert_eq!(rolled.slot, installed.slot);
    assert_eq!(rolled.previous_slot, stats.slot);
    assert_eq!(rolled.version, "v-a");
    assert_eq!(store.status().unwrap().unwrap().slot, installed.slot);

    let rolled_back = store.rollback().unwrap();
    assert_eq!(rolled_back.slot, stats.slot);
    assert_eq!(rolled_back.version, "v-c");
    let status = store.status().unwrap().unwrap();
    assert_eq!(status.slot, stats.slot);

    // Corrupt the previous slot A; rollback must refuse and leave C active.
    let prev = previous_slot(&active).unwrap();
    assert_eq!(prev, installed.slot);
    let prev_geo = active.join(&prev).join("geocoder.bin");
    let mut bytes = std::fs::read(&prev_geo).unwrap();
    bytes[0] ^= 0xff;
    std::fs::write(&prev_geo, &bytes).unwrap();
    assert!(store.rollback().is_err());
    let status = store.status().unwrap().unwrap();
    assert_eq!(status.slot, stats.slot);
    assert_eq!(status.version, "v-c");
}

#[test]
fn cli_install_verify_status_update() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let container_c = dir.path().join("c.scootiemap");
    let records_a = records_for("Road 37");
    let records_c = records_for("North Avenue 37");
    let geocoder = small_geocoder();
    build_container(&container_a, "v-a", &tiles_a(), &records_a, &geocoder);
    build_container(&container_c, "v-c", &tiles_c(), &records_c, &geocoder);

    let args = vec![
        "scootie-mapstore".to_string(),
        "verify".to_string(),
        container_a.to_string_lossy().into_owned(),
    ];
    assert_eq!(scootie_mapstore::applet_main(args), 0);

    let args = vec![
        "scootie-mapstore".to_string(),
        "install".to_string(),
        container_a.to_string_lossy().into_owned(),
        "--active".to_string(),
        active.to_string_lossy().into_owned(),
    ];
    assert_eq!(scootie_mapstore::applet_main(args), 0);

    let args = vec![
        "scootie-mapstore".to_string(),
        "status".to_string(),
        "--active".to_string(),
        active.to_string_lossy().into_owned(),
    ];
    assert_eq!(scootie_mapstore::applet_main(args), 0);

    let args = vec![
        "scootie-mapstore".to_string(),
        "update".to_string(),
        "--target".to_string(),
        container_c.to_string_lossy().into_owned(),
        "--active".to_string(),
        active.to_string_lossy().into_owned(),
    ];
    assert_eq!(scootie_mapstore::applet_main(args), 0);
    let store = Store::new(&active);
    assert_eq!(store.status().unwrap().unwrap().version, "v-c");
}

fn start_test_bus(dir: &Path) -> PathBuf {
    let socket = dir.join("bus.sock");
    let broker = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
    broker.seed_settings().unwrap();
    let listener = broker::bind(&socket).unwrap();
    thread::spawn(move || {
        let _ = broker::serve(broker, listener);
    });
    socket
}

fn open_map_session(client: &mut Client, tag: &str, target: &[u8]) {
    let digest = scootie_router_format::hex(&scootie_router_format::sha256(target));
    open_map_session_with_sha(client, tag, target, &digest);
}

fn open_map_session_with_sha(client: &mut Client, tag: &str, target: &[u8], digest: &str) {
    client
        .state_push(
            StateKey::Ota,
            &[
                (map_field("range-session"), Val::Text("open".into())),
                (map_field("range-tag"), Val::Text(tag.into())),
                (
                    map_field("range-image-size"),
                    Val::Text(target.len().to_string()),
                ),
                (map_field("range-zck-sha256"), Val::Text(digest.to_string())),
                (map_field("range-max-in-flight"), Val::Text("4".into())),
            ],
        )
        .unwrap();
}

struct PhoneServer {
    stop: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<(u64, u32)>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl PhoneServer {
    fn spawn(
        socket: PathBuf,
        target: Vec<u8>,
        reverse_frames: bool,
        close_on_request: bool,
    ) -> Self {
        Self::spawn_with_drop(socket, target, reverse_frames, close_on_request, 0)
    }

    fn spawn_with_drop(
        socket: PathBuf,
        target: Vec<u8>,
        reverse_frames: bool,
        close_on_request: bool,
        ignore_first_requests: usize,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop_thread = stop.clone();
        let requests_thread = requests.clone();
        let handle = thread::spawn(move || {
            let mut client = Client::connect(&socket).unwrap();
            let mut close_on_request = close_on_request;
            let mut ignore_requests = ignore_first_requests;
            while !stop_thread.load(Ordering::Relaxed) {
                match client.queue_receive(Q_OTA_REQ_MAP, 50) {
                    Ok(Some(payload)) => {
                        let text = String::from_utf8_lossy(&payload);
                        let parsed = text.trim().strip_prefix("range-req:").and_then(|rest| {
                            let (offset, len) = rest.split_once(':')?;
                            Some((offset.parse::<u64>().ok()?, len.parse::<u32>().ok()?))
                        });
                        let Some((offset, len)) = parsed else {
                            continue;
                        };
                        requests_thread.lock().unwrap().push((offset, len));
                        if ignore_requests > 0 {
                            ignore_requests -= 1;
                            continue;
                        }
                        if close_on_request {
                            close_on_request = false;
                            let _ = client.state_push(
                                StateKey::Ota,
                                &[(map_field("range-session"), Val::Text(String::new()))],
                            );
                            continue;
                        }
                        let end = (offset as usize) + (len as usize);
                        if end > target.len() {
                            continue;
                        }
                        let slice = &target[offset as usize..end];
                        let piece_len = 900usize;
                        let mut pieces: Vec<Vec<u8>> = slice
                            .chunks(piece_len)
                            .map(|chunk| chunk.to_vec())
                            .collect();
                        if reverse_frames {
                            pieces.reverse();
                        }
                        let mut offset_cursor = offset;
                        if reverse_frames {
                            // Offsets must still match each payload's absolute position.
                            let mut positioned: Vec<(u64, Vec<u8>)> = Vec::new();
                            let mut pos = offset;
                            for chunk in slice.chunks(piece_len) {
                                positioned.push((pos, chunk.to_vec()));
                                pos += chunk.len() as u64;
                            }
                            positioned.reverse();
                            for (at, piece) in positioned {
                                let mut frame = at.to_le_bytes().to_vec();
                                frame.extend_from_slice(&piece);
                                let _ = client.queue_send(Q_OTA_RANGE_MAP, &frame);
                            }
                        } else {
                            for piece in pieces {
                                let mut frame = offset_cursor.to_le_bytes().to_vec();
                                frame.extend_from_slice(&piece);
                                let _ = client.queue_send(Q_OTA_RANGE_MAP, &frame);
                                offset_cursor += piece.len() as u64;
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(_) => thread::sleep(Duration::from_millis(10)),
                }
            }
        });
        Self {
            stop,
            requests,
            handle: Some(handle),
        }
    }

    fn requests(&self) -> Vec<(u64, u32)> {
        self.requests.lock().unwrap().clone()
    }

    fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn ota_field(client: &mut Client, name: &str) -> String {
    let ota = client.state_get(StateKey::Ota).unwrap();
    ota.get(&map_field(name))
        .map(ToString::to_string)
        .unwrap_or_default()
}

#[test]
fn ble_service_full_update_a_to_c_and_up_to_date() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let container_c = dir.path().join("c.scootiemap");
    let records_a = records_for("Road 37");
    let records_c = records_for("North Avenue 37");
    let geocoder = small_geocoder();
    build_container(&container_a, "v-a", &tiles_a(), &records_a, &geocoder);
    let summary_c = build_container(&container_c, "v-c", &tiles_c(), &records_c, &geocoder);
    let store = Store::new(&active);
    store.install(&container_a).unwrap();
    let initial_status = store.status().unwrap().unwrap();

    let target_bytes = std::fs::read(&container_c).unwrap();
    let socket = start_test_bus(dir.path());
    let mut controller = Client::connect(&socket).unwrap();
    open_map_session(&mut controller, "v-c", &target_bytes);
    let phone = PhoneServer::spawn(socket.clone(), target_bytes.clone(), true, false);

    let mut service = MapService::connect(&socket, &active)
        .unwrap()
        .with_reader_timeout(Duration::from_millis(200))
        .with_reader_retries(2);
    let system = controller.state_get(StateKey::System).unwrap();
    assert_eq!(system.get("map-version").unwrap().to_string(), "v-a");
    assert_eq!(
        system.get("map-region").unwrap().to_string(),
        initial_status.region
    );
    assert_eq!(
        system.get("map-root").unwrap().to_string(),
        initial_status.root
    );
    controller
        .queue_send(Q_UPDATE_MAP, b"range-session:open:v-c")
        .unwrap();
    let outcome = service
        .process_next(Duration::from_secs(10))
        .unwrap()
        .expect("service should process the open request");
    let stats = match outcome {
        ServiceOutcome::Updated(stats) => stats,
        other => panic!("unexpected service outcome: {other:?}"),
    };
    assert!(!stats.up_to_date);
    assert_eq!(stats.target_version, "v-c");
    assert_eq!(
        stats.target_root,
        scootie_router_format::hex(&summary_c.root)
    );
    assert_eq!(store.status().unwrap().unwrap().version, "v-c");
    let mut expected_tiles = tiles_c();
    expected_tiles.sort_by_key(|(k, _)| *k);
    assert_eq!(
        read_tiles(&active.join("current/map.mbtiles")).unwrap(),
        expected_tiles
    );
    assert_eq!(
        std::fs::read(active.join("current/geocoder.bin")).unwrap(),
        geocoder
    );
    let router_manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(active.join("current/router/manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        router_manifest["root_hash"],
        scootie_router_format::hex(&scootie_router_format::root_hash(&records_c).unwrap())
    );

    let requests = phone.requests();
    assert!(!requests.is_empty());
    assert!(requests.iter().all(|(offset, len)| *len > 0
        && *len <= scootie_mapstore::ble::REQUEST_CHUNK_LEN
        && offset + u64::from(*len) <= target_bytes.len() as u64));

    assert_eq!(ota_field(&mut controller, "status"), "success");
    assert_eq!(ota_field(&mut controller, "update-version"), "v-c");
    assert!(
        ota_field(&mut controller, "fetched")
            .parse::<u64>()
            .unwrap()
            > 0
    );
    assert!(ota_field(&mut controller, "reused").parse::<u64>().is_ok());
    assert_eq!(ota_field(&mut controller, "download-progress"), "100");
    assert_eq!(ota_field(&mut controller, "error-message"), "");
    let system = controller.state_get(StateKey::System).unwrap();
    assert_eq!(system.get("map-version").unwrap().to_string(), "v-c");
    assert_eq!(system.get("map-region").unwrap().to_string(), "bb");
    assert_eq!(
        system.get("map-root").unwrap().to_string(),
        stats.target_root
    );

    // Re-open the same target: the service sees the installed root and reports
    // up_to_date without switching slots.
    let slot_before = store.status().unwrap().unwrap().slot;
    open_map_session(&mut controller, "v-c", &target_bytes);
    controller
        .queue_send(Q_UPDATE_MAP, b"range-session:open:v-c")
        .unwrap();
    let outcome = service
        .process_next(Duration::from_secs(10))
        .unwrap()
        .unwrap();
    let stats = match outcome {
        ServiceOutcome::Updated(stats) => stats,
        other => panic!("unexpected service outcome: {other:?}"),
    };
    assert!(stats.up_to_date);
    assert_eq!(store.status().unwrap().unwrap().slot, slot_before);
    assert_eq!(ota_field(&mut controller, "status"), "up_to_date");
    assert_eq!(ota_field(&mut controller, "download-progress"), "100");

    controller
        .queue_send(Q_UPDATE_MAP, b"range-session:end")
        .unwrap();
    assert!(matches!(
        service.process_next(Duration::from_secs(1)).unwrap(),
        Some(ServiceOutcome::Ended)
    ));
    phone.stop();
}

#[test]
fn ble_service_reports_corrupt_target_error_and_keeps_active() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let container_c = dir.path().join("c.scootiemap");
    let records_a = records_for("Road 37");
    let records_c = records_for("North Avenue 37");
    let geocoder = small_geocoder();
    build_container(&container_a, "v-a", &tiles_a(), &records_a, &geocoder);
    build_container(&container_c, "v-c", &tiles_c(), &records_c, &geocoder);
    let store = Store::new(&active);
    let installed = store.install(&container_a).unwrap();

    let mut corrupt = std::fs::read(&container_c).unwrap();
    corrupt[0] ^= 0xff;
    let socket = start_test_bus(dir.path());
    let mut controller = Client::connect(&socket).unwrap();
    open_map_session(&mut controller, "v-c", &corrupt);
    let phone = PhoneServer::spawn(socket.clone(), corrupt, false, false);
    let mut service = MapService::connect(&socket, &active)
        .unwrap()
        .with_reader_timeout(Duration::from_millis(200))
        .with_reader_retries(2);
    controller
        .queue_send(Q_UPDATE_MAP, b"range-session:open:v-c")
        .unwrap();
    let outcome = service
        .process_next(Duration::from_secs(10))
        .unwrap()
        .unwrap();
    assert!(matches!(outcome, ServiceOutcome::Failed(_)), "{outcome:?}");
    assert_eq!(ota_field(&mut controller, "status"), "error");
    assert!(!ota_field(&mut controller, "error-message").is_empty());
    assert_eq!(store.status().unwrap().unwrap().slot, installed.slot);
    assert_eq!(store.status().unwrap().unwrap().version, "v-a");
    let system = controller.state_get(StateKey::System).unwrap();
    assert_eq!(system.get("map-version").unwrap().to_string(), "v-a");
    assert_eq!(system.get("map-region").unwrap().to_string(), "bb");
    assert_eq!(
        system.get("map-root").unwrap().to_string(),
        store.status().unwrap().unwrap().root
    );
    phone.stop();
}

#[test]
fn ble_reader_retries_lost_request_over_bus() {
    let dir = tempfile::tempdir().unwrap();
    let container_a = dir.path().join("a.scootiemap");
    let records_a = records_for("Road 37");
    let geocoder = small_geocoder();
    build_container(&container_a, "v-a", &tiles_a(), &records_a, &geocoder);
    let target = std::fs::read(&container_a).unwrap();

    let socket = start_test_bus(dir.path());
    let mut controller = Client::connect(&socket).unwrap();
    open_map_session(&mut controller, "v-a", &target);
    let phone = PhoneServer::spawn_with_drop(socket.clone(), target.clone(), false, false, 1);
    let reader = BleRangeReader::from_bus(&socket)
        .unwrap()
        .with_frame_timeout(Duration::from_millis(80))
        .with_max_retries(2);
    let mut header = vec![0u8; 128];
    read_exact_at(&reader, 0, &mut header).unwrap();
    assert_eq!(&header[..], &target[..128]);
    let requests = phone.requests();
    assert!(
        requests.len() >= 2,
        "expected a retry request, got {requests:?}"
    );
    assert_eq!(requests[0], requests[1]);
    phone.stop();
}

#[test]
fn ble_service_reports_aborted_session_error() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let container_c = dir.path().join("c.scootiemap");
    let records_a = records_for("Road 37");
    let records_c = records_for("North Avenue 37");
    let geocoder = small_geocoder();
    build_container(&container_a, "v-a", &tiles_a(), &records_a, &geocoder);
    build_container(&container_c, "v-c", &tiles_c(), &records_c, &geocoder);
    let store = Store::new(&active);
    let installed = store.install(&container_a).unwrap();

    let target_bytes = std::fs::read(&container_c).unwrap();
    let socket = start_test_bus(dir.path());
    let mut controller = Client::connect(&socket).unwrap();
    open_map_session(&mut controller, "v-c", &target_bytes);
    let phone = PhoneServer::spawn(socket.clone(), target_bytes, false, true);
    let mut service = MapService::connect(&socket, &active)
        .unwrap()
        .with_reader_timeout(Duration::from_millis(100))
        .with_reader_retries(5);
    controller
        .queue_send(Q_UPDATE_MAP, b"range-session:open:v-c")
        .unwrap();
    let outcome = service
        .process_next(Duration::from_secs(10))
        .unwrap()
        .unwrap();
    match outcome {
        ServiceOutcome::Failed(message) => {
            assert!(message.contains("closed"), "unexpected error: {message}");
        }
        other => panic!("unexpected service outcome: {other:?}"),
    }
    assert_eq!(ota_field(&mut controller, "status"), "error");
    assert!(!ota_field(&mut controller, "error-message").is_empty());
    assert_eq!(store.status().unwrap().unwrap().slot, installed.slot);
    phone.stop();
}

#[test]
fn install_row_pack_container_materializes_scrrow_pack() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let records_a = records_for("Road 37");
    let tiles = tiles_a();
    let geocoder = small_geocoder();
    let summary_a = build_row_pack_container(&container_a, "v-a", &tiles, &records_a, &geocoder);

    let store = Store::new(&active);
    let outcome = store.install(&container_a).unwrap();
    assert!(!outcome.up_to_date);
    assert_eq!(
        outcome.root_hex,
        scootie_router_format::hex(&summary_a.root)
    );
    let slot_dir = active.join(&outcome.slot);
    let router_bytes = std::fs::read(slot_dir.join("router/base.pack")).unwrap();
    assert!(router_bytes.starts_with(row::ROW_PACK_MAGIC));
    let (decoded, pack_summary) = row::decode_row_pack(&router_bytes).unwrap();
    let mut expected = records_a.clone();
    sort_records(&mut expected);
    assert_eq!(decoded, expected);
    let router_manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(slot_dir.join("router/manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        router_manifest["root_hash"],
        scootie_router_format::hex(&pack_summary.root_hash)
    );
    assert_eq!(
        router_manifest["base_sha256"],
        scootie_router_format::hex(&pack_summary.file_sha256)
    );
    assert_eq!(
        router_manifest["counts"],
        serde_json::to_value(RecordCounts::from_records(&expected)).unwrap()
    );
    let index = read_index_file(&slot_dir.join("index.bin")).unwrap();
    assert_eq!(index.header.index_root, summary_a.root);
    assert_eq!(store.status().unwrap().unwrap().version, "v-a");

    let again = store.install(&container_a).unwrap();
    assert!(again.up_to_date);
    assert_eq!(again.slot, outcome.slot);
}

#[test]
fn install_rowgeo_container_writes_geocoder_pack_and_materializes_bin() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let records_a = records_for("Road 37");
    let tiles_old = tiles_a();
    let geocoder_a = pack_smgc("Town", "Main Street");
    let summary_a =
        build_rowgeo_container(&container_a, "v-a", &tiles_old, &records_a, &geocoder_a);
    let store = Store::new(&active);
    let installed = store.install(&container_a).unwrap();
    assert_eq!(
        installed.root_hex,
        scootie_router_format::hex(&summary_a.root)
    );
    let slot_dir = active.join(&installed.slot);
    let expected_pack = geocoder_pack::encode_smgc_v1_to_pack(&geocoder_a).unwrap();
    let expected_summary = geocoder_pack::geocoder_pack_summary(&expected_pack).unwrap();
    assert_eq!(
        std::fs::read(slot_dir.join("geocoder.pack")).unwrap(),
        expected_pack
    );
    assert_eq!(
        std::fs::read(slot_dir.join("geocoder.bin")).unwrap(),
        geocoder_a
    );
    let manifest = read_slot_json(&store);
    assert_eq!(
        manifest["geocoder_pack"]["root"],
        scootie_router_format::hex(&expected_summary.root_hash)
    );
    assert_eq!(
        manifest["geocoder_pack"]["sha256"],
        scootie_router_format::hex(&expected_summary.file_sha256)
    );
    assert_eq!(
        manifest["geocoder_pack"]["index_sha256"],
        scootie_router_format::hex(&expected_summary.index_sha256)
    );
    assert_eq!(manifest["geocoder_pack"]["len"], expected_summary.file_len);
    assert_eq!(manifest["geocoder_pack"]["house_count"], 1);
    let index = read_index_file(&slot_dir.join("index.bin")).unwrap();
    assert_eq!(index.header.index_root, summary_a.root);
    assert_eq!(store.status().unwrap().unwrap().version, "v-a");

    // A second rowgeo install makes A the rollback target; full validation
    // must cover geocoder.pack against its manifest metadata.
    let container_c = dir.path().join("c.scootiemap");
    let records_c = records_for("North Avenue 37");
    build_rowgeo_container(&container_c, "v-c", &tiles_c(), &records_c, &geocoder_a);
    let installed_c = store.install(&container_c).unwrap();
    assert!(!installed_c.up_to_date);
    assert_eq!(
        previous_slot(&active).as_deref(),
        Some(installed.slot.as_str())
    );
    let pack_path = slot_dir.join("geocoder.pack");
    let saved_pack = std::fs::read(&pack_path).unwrap();
    let mut bad_pack = saved_pack.clone();
    bad_pack[200] ^= 0x40;
    std::fs::write(&pack_path, &bad_pack).unwrap();
    assert!(store.rollback().is_err());
    assert_eq!(store.status().unwrap().unwrap().slot, installed_c.slot);
    std::fs::write(&pack_path, &saved_pack).unwrap();
    let rolled = store.rollback().unwrap();
    assert_eq!(rolled.slot, installed.slot);
    assert_eq!(rolled.version, "v-a");
    assert_eq!(
        std::fs::read(active.join("current/geocoder.bin")).unwrap(),
        geocoder_a
    );
}

#[test]
fn patch_update_applies_router_tiles_geocoder_and_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let records_a = records_for("Road 37");
    let tiles_old = tiles_a();
    let geocoder_a = pack_smgc("Town", "Main Street");
    let summary_a =
        build_rowgeo_container(&container_a, "v-a", &tiles_old, &records_a, &geocoder_a);
    let store = Store::new(&active);
    let installed = store.install(&container_a).unwrap();

    let records_c = records_for("North Avenue 37");
    let tiles_new = tiles_c();
    let geocoder_c = pack_smgc("Town", "Third Street");
    let metadata_c = metadata("v-c");
    let patch = build_patch_between(
        summary_a.root,
        &records_a,
        &tiles_old,
        &geocoder_a,
        &records_c,
        &tiles_new,
        &geocoder_c,
        &metadata_c,
        "bb",
        "v-c",
    );
    let patch_bytes = encode_compact_patch(&patch, &records_c);
    let patch_path = dir.path().join("a-to-c.patch");
    std::fs::write(&patch_path, &patch_bytes).unwrap();

    let stats = store.update(patch_path.to_str().unwrap()).unwrap();
    assert!(!stats.up_to_date);
    assert_eq!(stats.target_version, "v-c");
    assert_eq!(
        stats.target_root,
        scootie_router_format::hex(&patch.target_root)
    );
    assert_eq!(stats.tiles_changed, 1);
    assert_eq!(stats.tiles_added, 1);
    assert_eq!(stats.tiles_removed, 1);
    assert_eq!(stats.tiles_unchanged, 2);
    assert_eq!(stats.router_chunks_fetched, 1);
    assert_eq!(stats.router_chunks_reused, 0);
    assert!(stats.geocoder_chunks_fetched >= 1);
    assert_eq!(
        stats.geocoder_chunks_reused + stats.geocoder_chunks_fetched,
        patch.geocoder_chunks_count
    );
    assert_eq!(stats.fetched_bytes, patch_bytes.len() as u64);
    assert_ne!(stats.slot, installed.slot);
    assert_eq!(
        previous_slot(&active).as_deref(),
        Some(installed.slot.as_str())
    );

    let slot_dir = active.join(&stats.slot);
    let mut expected_tiles = tiles_new.clone();
    expected_tiles.sort_by_key(|(key, _)| *key);
    assert_eq!(
        read_tiles(&slot_dir.join("map.mbtiles")).unwrap(),
        expected_tiles
    );
    let conn = rusqlite::Connection::open(slot_dir.join("map.mbtiles")).unwrap();
    let version_row: String = conn
        .query_row(
            "SELECT value FROM metadata WHERE name = 'version'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(version_row, "v-c");
    let config_hash: String = conn
        .query_row(
            "SELECT value FROM metadata WHERE name = 'config_hash'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(config_hash, "cfg-hash");
    drop(conn);
    assert_eq!(
        std::fs::read(slot_dir.join("geocoder.bin")).unwrap(),
        geocoder_c
    );
    let expected_pack_c = geocoder_pack::encode_smgc_v1_to_pack(&geocoder_c).unwrap();
    assert_eq!(
        std::fs::read(slot_dir.join("geocoder.pack")).unwrap(),
        expected_pack_c
    );
    assert_eq!(
        std::fs::read(slot_dir.join("metadata.bin")).unwrap(),
        metadata_c
    );
    let router_bytes = std::fs::read(slot_dir.join("router/base.pack")).unwrap();
    assert!(router_bytes.starts_with(row::ROW_PACK_MAGIC));
    let (decoded_records, router_summary) = row::decode_row_pack(&router_bytes).unwrap();
    let mut expected_records = records_c.clone();
    sort_records(&mut expected_records);
    assert_eq!(decoded_records, expected_records);
    assert_eq!(router_summary.root_hash, patch.router_records_root);
    assert_eq!(router_summary.file_sha256, patch.router_pack_sha256);
    let router_manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(slot_dir.join("router/manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        router_manifest["root_hash"],
        scootie_router_format::hex(&router_summary.root_hash)
    );
    assert_eq!(router_manifest["config_hash"], "cfg-hash");
    assert_eq!(router_manifest["input_hash"], "in-hash");

    let manifest = read_slot_json(&store);
    assert_eq!(manifest["version"], "v-c");
    assert_eq!(
        manifest["root"],
        scootie_router_format::hex(&patch.target_root)
    );
    assert_eq!(
        manifest["tile_root"],
        scootie_router_format::hex(&patch.tile_root)
    );
    assert_eq!(
        manifest["router_root"],
        scootie_router_format::hex(&patch.router_root)
    );
    assert_eq!(
        manifest["geocoder_root"],
        scootie_router_format::hex(&patch.geocoder_root)
    );
    assert_eq!(
        manifest["geocoder_pack"]["root"],
        scootie_router_format::hex(&patch.geocoder_pack_root)
    );
    assert_eq!(
        manifest["geocoder_pack"]["sha256"],
        scootie_router_format::hex(&patch.geocoder_pack_sha256)
    );
    assert_eq!(manifest["geocoder_pack"]["len"], patch.geocoder_pack_len);
    assert_eq!(store.status().unwrap().unwrap().version, "v-c");
    let index_bytes = std::fs::read(slot_dir.join("index.bin")).unwrap();
    assert!(index_bytes.starts_with(b"SCSLOT01"));

    // A no-op patch whose target is the active root reports up to date.
    let noop = build_patch_between(
        patch.target_root,
        &records_c,
        &tiles_new,
        &geocoder_c,
        &records_c,
        &tiles_new,
        &geocoder_c,
        &metadata_c,
        "bb",
        "v-c",
    );
    let noop_bytes = encode_compact_patch(&noop, &records_c);
    let noop_path = dir.path().join("noop.patch");
    std::fs::write(&noop_path, &noop_bytes).unwrap();
    let again = store.update(noop_path.to_str().unwrap()).unwrap();
    assert!(again.up_to_date);
    assert_eq!(again.slot, stats.slot);
    assert_eq!(again.target_version, "v-c");
    assert_eq!(again.fetched_bytes, noop_bytes.len() as u64);
}

#[test]
fn patch_from_legacy_slot_then_next_patch_and_rollback_validate() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let records_a = records_for("Road 37");
    let tiles_old = tiles_a();
    let geocoder_a = pack_smgc("Town", "Main Street");
    let summary_a = build_container(&container_a, "v-a", &tiles_old, &records_a, &geocoder_a);
    let store = Store::new(&active);
    let installed = store.install(&container_a).unwrap();

    let records_c = records_for("North Avenue 37");
    let tiles_c_map = tiles_c();
    let geocoder_c = pack_smgc("Town", "Third Street");
    let metadata_c = metadata("v-c");
    let patch_c = build_patch_between(
        summary_a.root,
        &records_a,
        &tiles_old,
        &geocoder_a,
        &records_c,
        &tiles_c_map,
        &geocoder_c,
        &metadata_c,
        "bb",
        "v-c",
    );
    let patch_c_bytes = encode_compact_patch(&patch_c, &records_c);
    let patch_c_path = dir.path().join("a-to-c.patch");
    std::fs::write(&patch_c_path, &patch_c_bytes).unwrap();
    let stats_c = store.update(patch_c_path.to_str().unwrap()).unwrap();
    assert_eq!(
        stats_c.target_root,
        scootie_router_format::hex(&patch_c.target_root)
    );
    let slot_c = active.join(&stats_c.slot);
    let migrated_pack = std::fs::read(slot_c.join("router/base.pack")).unwrap();
    assert!(migrated_pack.starts_with(row::ROW_PACK_MAGIC));

    let mut records_d = records_for("East Avenue 37");
    records_d.push(
        NameRecord {
            text: "Extra Road".to_string(),
        }
        .raw(999),
    );
    let mut tiles_d = tiles_c_map.clone();
    tiles_d[0].1 = b"tile-a-v-d".to_vec();
    let geocoder_d = pack_smgc("Town", "Fourth Street");
    let metadata_d = metadata("v-d");
    let patch_d = build_patch_between(
        patch_c.target_root,
        &records_c,
        &tiles_c_map,
        &geocoder_c,
        &records_d,
        &tiles_d,
        &geocoder_d,
        &metadata_d,
        "bb",
        "v-d",
    );
    let patch_d_bytes = encode_compact_patch(&patch_d, &records_d);
    let patch_d_path = dir.path().join("c-to-d.patch");
    std::fs::write(&patch_d_path, &patch_d_bytes).unwrap();
    let stats_d = store.update(patch_d_path.to_str().unwrap()).unwrap();
    assert_eq!(
        stats_d.target_root,
        scootie_router_format::hex(&patch_d.target_root)
    );
    assert_eq!(
        previous_slot(&active).as_deref(),
        Some(stats_c.slot.as_str())
    );
    assert_eq!(store.status().unwrap().unwrap().version, "v-d");

    // Rollback validates the patch-created C slot fully (summary index path).
    let rolled_c = store.rollback().unwrap();
    assert_eq!(rolled_c.slot, stats_c.slot);
    assert_eq!(rolled_c.version, "v-c");
    assert_eq!(
        std::fs::read(slot_c.join("geocoder.bin")).unwrap(),
        geocoder_c
    );
    assert_eq!(
        std::fs::read(slot_c.join("geocoder.pack")).unwrap(),
        geocoder_pack::encode_smgc_v1_to_pack(&geocoder_c).unwrap()
    );
    assert_eq!(
        std::fs::read(slot_c.join("metadata.bin")).unwrap(),
        metadata_c
    );
    let c_pack = std::fs::read(slot_c.join("router/base.pack")).unwrap();
    let (c_records, _) = row::decode_row_pack(&c_pack).unwrap();
    let mut expected_c_records = records_c.clone();
    sort_records(&mut expected_c_records);
    assert_eq!(c_records, expected_c_records);
    let mut expected_c_tiles = tiles_c_map.clone();
    expected_c_tiles.sort_by_key(|(key, _)| *key);
    assert_eq!(
        read_tiles(&slot_c.join("map.mbtiles")).unwrap(),
        expected_c_tiles
    );

    let rolled_d = store.rollback().unwrap();
    assert_eq!(rolled_d.slot, stats_d.slot);
    assert_eq!(rolled_d.version, "v-d");
    assert_eq!(store.status().unwrap().unwrap().version, "v-d");
    assert_ne!(installed.slot, stats_c.slot);

    // A tampered patched-slot geocoder.pack must block rollback to C.
    let pack_path = slot_c.join("geocoder.pack");
    let mut bad_pack = std::fs::read(&pack_path).unwrap();
    bad_pack[200] ^= 0x20;
    std::fs::write(&pack_path, &bad_pack).unwrap();
    assert!(store.rollback().is_err());
    assert_eq!(store.status().unwrap().unwrap().slot, stats_d.slot);
    assert_eq!(store.status().unwrap().unwrap().version, "v-d");
}

#[test]
fn patch_failures_preserve_active_slot() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let records_a = records_for("Road 37");
    let tiles_old = tiles_a();
    let geocoder_a = pack_smgc("Town", "Main Street");
    let summary_a =
        build_row_pack_container(&container_a, "v-a", &tiles_old, &records_a, &geocoder_a);
    let store = Store::new(&active);
    let installed = store.install(&container_a).unwrap();
    let slot_dir = active.join(&installed.slot);
    let mbtiles_before = std::fs::read(slot_dir.join("map.mbtiles")).unwrap();
    let geocoder_before = std::fs::read(slot_dir.join("geocoder.bin")).unwrap();
    let router_before = std::fs::read(slot_dir.join("router/base.pack")).unwrap();
    let index_before = std::fs::read(slot_dir.join("index.bin")).unwrap();
    let manifest_before = std::fs::read(slot_dir.join("manifest.json")).unwrap();
    let assert_intact = |label: &str| {
        let status = store.status().unwrap().unwrap();
        assert_eq!(status.slot, installed.slot, "{label}");
        assert_eq!(status.version, "v-a", "{label}");
        assert_eq!(
            std::fs::read(slot_dir.join("map.mbtiles")).unwrap(),
            mbtiles_before,
            "{label}"
        );
        assert_eq!(
            std::fs::read(slot_dir.join("geocoder.bin")).unwrap(),
            geocoder_before,
            "{label}"
        );
        assert_eq!(
            std::fs::read(slot_dir.join("router/base.pack")).unwrap(),
            router_before,
            "{label}"
        );
        assert_eq!(
            std::fs::read(slot_dir.join("index.bin")).unwrap(),
            index_before,
            "{label}"
        );
        assert_eq!(
            std::fs::read(slot_dir.join("manifest.json")).unwrap(),
            manifest_before,
            "{label}"
        );
        assert_eq!(previous_slot(&active), None, "{label}");
        let stages = std::fs::read_dir(&active)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".stage-"))
            .count();
        assert_eq!(stages, 0, "{label}");
    };

    let records_c = records_for("North Avenue 37");
    let tiles_new = tiles_c();
    let geocoder_c = pack_smgc("Town", "Third Street");
    let metadata_c = metadata("v-c");
    let patch = build_patch_between(
        summary_a.root,
        &records_a,
        &tiles_old,
        &geocoder_a,
        &records_c,
        &tiles_new,
        &geocoder_c,
        &metadata_c,
        "bb",
        "v-c",
    );
    let patch_bytes = encode_compact_patch(&patch, &records_c);

    // Expected session SHA mismatch fails before any staging.
    let patch_path = dir.path().join("good.patch");
    std::fs::write(&patch_path, &patch_bytes).unwrap();
    let reader = scootie_mapstore::range::FileRangeReader::open(&patch_path).unwrap();
    let err = store
        .update_from_reader_with_sha(&reader, Some([0x5a; 32]))
        .unwrap_err();
    assert!(
        err.to_string().contains("SHA-256"),
        "unexpected error: {err}"
    );
    assert_intact("sha mismatch");

    // Tampered tile payload violates the patch tile root.
    let mut bad = patch.clone();
    bad.tile_puts[0].1[0] ^= 0xff;
    let bad_bytes = encode_compact_patch(&bad, &records_c);
    let bad_path = dir.path().join("bad-tile.patch");
    std::fs::write(&bad_path, &bad_bytes).unwrap();
    assert!(store.update(bad_path.to_str().unwrap()).is_err());
    assert_intact("tile tamper");

    // Wrong source image root.
    let mut bad = patch.clone();
    bad.source_root = Some([0x11; 32]);
    let bad_bytes = encode_compact_patch(&bad, &records_c);
    let bad_path = dir.path().join("bad-source.patch");
    std::fs::write(&bad_path, &bad_bytes).unwrap();
    assert!(store.update(bad_path.to_str().unwrap()).is_err());
    assert_intact("source root");

    // Tampered geocoder row payload violates the target pack root/hash.
    let mut bad = patch.clone();
    bad.geocoder_puts[0].payload[0] ^= 0x55;
    let bad_bytes = encode_compact_patch(&bad, &records_c);
    let bad_path = dir.path().join("bad-geocoder.patch");
    std::fs::write(&bad_path, &bad_bytes).unwrap();
    assert!(store.update(bad_path.to_str().unwrap()).is_err());
    assert_intact("geocoder tamper");

    // Truncated patch.
    let truncated_path = dir.path().join("truncated.patch");
    std::fs::write(&truncated_path, &patch_bytes[..patch_bytes.len() / 2]).unwrap();
    assert!(store.update(truncated_path.to_str().unwrap()).is_err());
    assert_intact("truncated");
}

#[test]
fn ble_service_applies_patch_with_retries_and_out_of_order_frames() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let records_a = records_for("Road 37");
    let tiles_old = tiles_a();
    let geocoder_a = pack_smgc("Town", "Main Street");
    let summary_a =
        build_rowgeo_container(&container_a, "v-a", &tiles_old, &records_a, &geocoder_a);
    let store = Store::new(&active);
    let installed = store.install(&container_a).unwrap();

    let records_c = records_for("North Avenue 37");
    let tiles_new = tiles_c();
    let geocoder_c = pack_smgc("Town", "Third Street");
    let metadata_c = metadata("v-c");
    let patch = build_patch_between(
        summary_a.root,
        &records_a,
        &tiles_old,
        &geocoder_a,
        &records_c,
        &tiles_new,
        &geocoder_c,
        &metadata_c,
        "bb",
        "v-c",
    );
    let patch_bytes = encode_compact_patch(&patch, &records_c);

    let socket = start_test_bus(dir.path());
    let mut controller = Client::connect(&socket).unwrap();
    open_map_session(&mut controller, "v-c", &patch_bytes);
    let phone = PhoneServer::spawn_with_drop(socket.clone(), patch_bytes.clone(), true, false, 1);
    let mut service = MapService::connect(&socket, &active)
        .unwrap()
        .with_reader_timeout(Duration::from_millis(150))
        .with_reader_retries(3);
    controller
        .queue_send(Q_UPDATE_MAP, b"range-session:open:v-c")
        .unwrap();
    let outcome = service
        .process_next(Duration::from_secs(10))
        .unwrap()
        .unwrap();
    let stats = match outcome {
        ServiceOutcome::Updated(stats) => stats,
        other => panic!("unexpected service outcome: {other:?}"),
    };
    assert!(!stats.up_to_date);
    assert_eq!(stats.target_version, "v-c");
    assert_eq!(
        stats.target_root,
        scootie_router_format::hex(&patch.target_root)
    );
    assert_eq!(stats.fetched_bytes, patch_bytes.len() as u64);
    assert_ne!(stats.slot, installed.slot);
    assert_eq!(store.status().unwrap().unwrap().version, "v-c");
    assert_eq!(read_tiles(&active.join("current/map.mbtiles")).unwrap(), {
        let mut expected = tiles_new;
        expected.sort_by_key(|(key, _)| *key);
        expected
    });
    assert_eq!(
        std::fs::read(active.join("current/geocoder.bin")).unwrap(),
        geocoder_c
    );
    assert_eq!(
        std::fs::read(active.join("current/geocoder.pack")).unwrap(),
        geocoder_pack::encode_smgc_v1_to_pack(&geocoder_c).unwrap()
    );
    let router_manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(active.join("current/router/manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        router_manifest["root_hash"],
        scootie_router_format::hex(&patch.router_records_root)
    );
    assert_eq!(ota_field(&mut controller, "status"), "success");
    assert_eq!(ota_field(&mut controller, "update-version"), "v-c");
    assert_eq!(
        ota_field(&mut controller, "fetched"),
        patch_bytes.len().to_string()
    );
    assert_eq!(ota_field(&mut controller, "download-progress"), "100");
    assert_eq!(ota_field(&mut controller, "error-message"), "");
    let system = controller.state_get(StateKey::System).unwrap();
    assert_eq!(system.get("map-version").unwrap().to_string(), "v-c");
    assert_eq!(
        system.get("map-root").unwrap().to_string(),
        stats.target_root
    );

    let requests = phone.requests();
    assert!(!requests.is_empty());
    assert!(requests.iter().all(|(offset, len)| *len > 0
        && *len <= scootie_mapstore::ble::REQUEST_CHUNK_LEN
        && offset + u64::from(*len) <= patch_bytes.len() as u64));
    assert!(requests.len() >= 2);
    assert!(requests
        .iter()
        .skip(1)
        .any(|request| *request == requests[0]));
    phone.stop();
}

#[test]
fn ble_service_patch_sha_mismatch_keeps_active() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let records_a = records_for("Road 37");
    let tiles_old = tiles_a();
    let geocoder_a = pack_smgc("Town", "Main Street");
    let summary_a =
        build_row_pack_container(&container_a, "v-a", &tiles_old, &records_a, &geocoder_a);
    let store = Store::new(&active);
    let installed = store.install(&container_a).unwrap();

    let records_c = records_for("North Avenue 37");
    let patch = build_patch_between(
        summary_a.root,
        &records_a,
        &tiles_old,
        &geocoder_a,
        &records_c,
        &tiles_c(),
        &pack_smgc("Town", "Third Street"),
        &metadata("v-c"),
        "bb",
        "v-c",
    );
    let patch_bytes = encode_compact_patch(&patch, &records_c);
    let wrong_digest = scootie_router_format::hex(&sha256(b"different patch"));
    let socket = start_test_bus(dir.path());
    let mut controller = Client::connect(&socket).unwrap();
    open_map_session_with_sha(&mut controller, "v-c", &patch_bytes, &wrong_digest);
    let phone = PhoneServer::spawn(socket.clone(), patch_bytes, false, false);
    let mut service = MapService::connect(&socket, &active)
        .unwrap()
        .with_reader_timeout(Duration::from_millis(200))
        .with_reader_retries(2);
    controller
        .queue_send(Q_UPDATE_MAP, b"range-session:open:v-c")
        .unwrap();
    let outcome = service
        .process_next(Duration::from_secs(10))
        .unwrap()
        .unwrap();
    match outcome {
        ServiceOutcome::Failed(message) => {
            assert!(message.contains("SHA-256"), "unexpected error: {message}");
        }
        other => panic!("unexpected service outcome: {other:?}"),
    }
    assert_eq!(ota_field(&mut controller, "status"), "error");
    assert!(!ota_field(&mut controller, "error-message").is_empty());
    assert_eq!(store.status().unwrap().unwrap().slot, installed.slot);
    assert_eq!(store.status().unwrap().unwrap().version, "v-a");
    phone.stop();
}

#[test]
fn legacy_chunk_geocoder_patch_path_still_applies() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let records_a = records_for("Road 37");
    let tiles_old = tiles_a();
    let geocoder_a = pack_smgc("Town", "Main Street");
    let summary_a =
        build_row_pack_container(&container_a, "v-a", &tiles_old, &records_a, &geocoder_a);
    let store = Store::new(&active);
    let installed = store.install(&container_a).unwrap();

    let records_c = records_for("North Avenue 37");
    let tiles_new = tiles_c();
    let geocoder_c = pack_smgc("Town", "Third Street");
    let metadata_c = metadata("v-c");
    let mut patch = build_patch_between(
        summary_a.root,
        &records_a,
        &tiles_old,
        &geocoder_a,
        &records_c,
        &tiles_new,
        &geocoder_c,
        &metadata_c,
        "bb",
        "v-c",
    );
    convert_to_legacy_chunk_patch(&mut patch, &geocoder_a, &geocoder_c);
    let patch_bytes = encode_compact_patch(&patch, &records_c);
    let patch_path = dir.path().join("legacy-chunks.patch");
    std::fs::write(&patch_path, &patch_bytes).unwrap();
    let stats = store.update(patch_path.to_str().unwrap()).unwrap();
    assert_eq!(
        stats.target_root,
        scootie_router_format::hex(&patch.target_root)
    );
    assert_ne!(stats.slot, installed.slot);
    assert_eq!(
        std::fs::read(active.join("current/geocoder.bin")).unwrap(),
        geocoder_c
    );
    assert_eq!(store.status().unwrap().unwrap().version, "v-c");
}

#[test]
fn scmap03_update_reuses_identical_rowgeo_geocoder_pack() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let records_a = records_for("Road 37");
    let tiles_old = tiles_a();
    let geocoder_a = pack_smgc("Town", "Main Street");
    build_rowgeo_container(&container_a, "v-a", &tiles_old, &records_a, &geocoder_a);
    let store = Store::new(&active);
    let installed = store.install(&container_a).unwrap();

    let container_c = dir.path().join("c.scootiemap");
    let records_c = records_for("North Avenue 37");
    let tiles_new = tiles_c();
    build_rowgeo_container(&container_c, "v-c", &tiles_new, &records_c, &geocoder_a);
    let stats = store.update(container_c.to_str().unwrap()).unwrap();
    assert_eq!(stats.geocoder_chunks_reused, 1);
    assert_eq!(stats.geocoder_chunks_fetched, 0);
    assert_ne!(stats.slot, installed.slot);
    let slot_dir = active.join(&stats.slot);
    assert_eq!(
        std::fs::read(slot_dir.join("geocoder.pack")).unwrap(),
        geocoder_pack::encode_smgc_v1_to_pack(&geocoder_a).unwrap()
    );
    assert_eq!(
        std::fs::read(slot_dir.join("geocoder.bin")).unwrap(),
        geocoder_a
    );
    assert_eq!(store.status().unwrap().unwrap().version, "v-c");
}

#[test]
fn scmap03_update_from_patched_slot_writes_full_index() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let records_a = records_for("Road 37");
    let tiles_old = tiles_a();
    let geocoder_a = pack_smgc("Town", "Main Street");
    let summary_a =
        build_row_pack_container(&container_a, "v-a", &tiles_old, &records_a, &geocoder_a);
    let store = Store::new(&active);
    let installed = store.install(&container_a).unwrap();

    let records_c = records_for("North Avenue 37");
    let tiles_c_map = tiles_c();
    let geocoder_c = pack_smgc("Town", "Third Street");
    let metadata_c = metadata("v-c");
    let patch = build_patch_between(
        summary_a.root,
        &records_a,
        &tiles_old,
        &geocoder_a,
        &records_c,
        &tiles_c_map,
        &geocoder_c,
        &metadata_c,
        "bb",
        "v-c",
    );
    let patch_bytes = encode_compact_patch(&patch, &records_c);
    let patch_path = dir.path().join("a-to-c.patch");
    std::fs::write(&patch_path, &patch_bytes).unwrap();
    let patch_stats = store.update(patch_path.to_str().unwrap()).unwrap();
    assert_eq!(
        patch_stats.target_root,
        scootie_router_format::hex(&patch.target_root)
    );

    let container_d = dir.path().join("d.scootiemap");
    let records_d = records_for("West Road 37");
    let mut tiles_d = tiles_c_map.clone();
    tiles_d[0].1 = b"tile-a-v-d".to_vec();
    let geocoder_d = pack_smgc("Town", "Fourth Street");
    let summary_d = build_rowgeo_container(&container_d, "v-d", &tiles_d, &records_d, &geocoder_d);
    let stats_d = store.update(container_d.to_str().unwrap()).unwrap();
    assert!(!stats_d.up_to_date);
    assert_eq!(
        stats_d.target_root,
        scootie_router_format::hex(&summary_d.root)
    );
    assert_ne!(stats_d.slot, patch_stats.slot);
    assert_eq!(
        previous_slot(&active).as_deref(),
        Some(patch_stats.slot.as_str())
    );
    assert_eq!(store.status().unwrap().unwrap().version, "v-d");
    let slot_dir = active.join(&stats_d.slot);
    let index = read_index_file(&slot_dir.join("index.bin")).unwrap();
    assert_eq!(index.header.index_root, summary_d.root);
    assert_eq!(
        std::fs::read(slot_dir.join("metadata.bin")).unwrap(),
        metadata("v-d")
    );
    let expected_pack_d = geocoder_pack::encode_smgc_v1_to_pack(&geocoder_d).unwrap();
    assert_eq!(
        std::fs::read(slot_dir.join("geocoder.pack")).unwrap(),
        expected_pack_d
    );
    assert_eq!(
        std::fs::read(slot_dir.join("geocoder.bin")).unwrap(),
        geocoder_d
    );
    let router_bytes = std::fs::read(slot_dir.join("router/base.pack")).unwrap();
    let (records, _) = row::decode_row_pack(&router_bytes).unwrap();
    let mut expected = records_d;
    sort_records(&mut expected);
    assert_eq!(records, expected);
    assert_ne!(installed.slot, stats_d.slot);
}

#[test]
fn patch_v4_applies_compressed_tile_codecs_and_geocoder_xor() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let records_a = records_for("Road 37");
    let records_c = records_for("North Avenue 37");
    let tiles_old = tiles_v4_old();
    let tiles_new = tiles_v4_new();
    let geocoder_a = pack_smgc("Town", "Main Street");
    let geocoder_c = pack_smgc("Town", "Main STREET");
    let summary_a =
        build_rowgeo_container(&container_a, "v-a", &tiles_old, &records_a, &geocoder_a);
    let store = Store::new(&active);
    let installed = store.install(&container_a).unwrap();

    let metadata_c = metadata("v-c");
    let patch = build_patch_between(
        summary_a.root,
        &records_a,
        &tiles_old,
        &geocoder_a,
        &records_c,
        &tiles_new,
        &geocoder_c,
        &metadata_c,
        "bb",
        "v-c",
    );
    let patch_bytes = encode_v4_patch(&patch, &records_c, &tiles_old, &geocoder_a);
    assert_eq!(&patch_bytes[..8], &patch::PATCH_MAGIC[..]);
    assert_eq!(patch_header_u32(&patch_bytes, 8), patch::PATCH_VERSION_V4);
    let flags = patch_header_u32(&patch_bytes, 12);
    assert_ne!(flags & patch::PATCH_FLAG_BODY_DEFLATE, 0);
    assert_ne!(flags & patch::PATCH_FLAG_TILE_CODEC, 0);
    assert_ne!(flags & patch::PATCH_FLAG_GEOCODER_XOR, 0);
    assert!(patch_header_u64(&patch_bytes, 578) > patch_header_u64(&patch_bytes, 586));

    let mut old_sorted = records_a.clone();
    sort_records(&mut old_sorted);
    let decoded = patch::decode_patch_with_base(&patch_bytes, &old_sorted).unwrap();
    assert!(decoded.tile_puts.is_empty());
    assert_eq!(decoded.tile_patches.len(), 4);
    let tile_patch = |k: TileKey| {
        decoded
            .tile_patches
            .iter()
            .find(|p| p.key == k)
            .unwrap_or_else(|| panic!("missing tile patch {k:?}"))
    };
    assert_eq!(
        tile_patch(key(6, 1, 1)).codec,
        patch::TILE_PUT_CODEC_DEFLATE_DICT
    );
    assert_eq!(tile_patch(key(6, 1, 2)).codec, patch::TILE_PUT_CODEC_RAW);
    assert_eq!(
        tile_patch(key(6, 1, 3)).codec,
        patch::TILE_PUT_CODEC_DEFLATE
    );
    assert_eq!(tile_patch(key(6, 1, 4)).codec, patch::TILE_PUT_CODEC_RAW);
    assert!(decoded.geocoder_puts.is_empty());
    assert!(!decoded.geocoder_row_patches.is_empty());
    assert!(decoded
        .geocoder_row_patches
        .iter()
        .any(|row| row.mode == patch::GEOCODER_ROW_MODE_XOR));

    let patch_path = dir.path().join("a-to-c-v4.patch");
    std::fs::write(&patch_path, &patch_bytes).unwrap();
    let stats = store.update(patch_path.to_str().unwrap()).unwrap();
    assert!(!stats.up_to_date);
    assert_eq!(stats.target_version, "v-c");
    assert_eq!(
        stats.target_root,
        scootie_router_format::hex(&patch.target_root)
    );
    assert_eq!(stats.tiles_changed, 2);
    assert_eq!(stats.tiles_added, 2);
    assert_eq!(stats.tiles_removed, 1);
    assert_eq!(stats.tiles_unchanged, 1);
    assert_eq!(stats.router_chunks_fetched, 1);
    assert_eq!(stats.router_chunks_reused, 0);
    assert!(stats.geocoder_chunks_fetched >= 1);
    assert_eq!(
        stats.geocoder_chunks_reused + stats.geocoder_chunks_fetched,
        patch.geocoder_chunks_count
    );
    assert_eq!(stats.fetched_bytes, patch_bytes.len() as u64);
    assert_ne!(stats.slot, installed.slot);
    assert_eq!(
        previous_slot(&active).as_deref(),
        Some(installed.slot.as_str())
    );

    let slot_dir = active.join(&stats.slot);
    let mut expected_tiles = tiles_new.clone();
    expected_tiles.sort_by_key(|(k, _)| *k);
    assert_eq!(
        read_tiles(&slot_dir.join("map.mbtiles")).unwrap(),
        expected_tiles
    );
    let conn = rusqlite::Connection::open(slot_dir.join("map.mbtiles")).unwrap();
    let version_row: String = conn
        .query_row(
            "SELECT value FROM metadata WHERE name = 'version'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(version_row, "v-c");
    let config_hash: String = conn
        .query_row(
            "SELECT value FROM metadata WHERE name = 'config_hash'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(config_hash, "cfg-hash");
    drop(conn);
    assert_eq!(
        std::fs::read(slot_dir.join("geocoder.bin")).unwrap(),
        geocoder_c
    );
    let expected_pack = geocoder_pack::encode_smgc_v1_to_pack(&geocoder_c).unwrap();
    let expected_summary = geocoder_pack::geocoder_pack_summary(&expected_pack).unwrap();
    assert_eq!(
        std::fs::read(slot_dir.join("geocoder.pack")).unwrap(),
        expected_pack
    );
    assert_eq!(
        std::fs::read(slot_dir.join("metadata.bin")).unwrap(),
        metadata_c
    );
    let router_bytes = std::fs::read(slot_dir.join("router/base.pack")).unwrap();
    assert!(router_bytes.starts_with(row::ROW_PACK_MAGIC));
    let (decoded_records, router_summary) = row::decode_row_pack(&router_bytes).unwrap();
    let mut expected_records = records_c.clone();
    sort_records(&mut expected_records);
    assert_eq!(decoded_records, expected_records);
    assert_eq!(router_summary.root_hash, patch.router_records_root);
    assert_eq!(router_summary.file_sha256, patch.router_pack_sha256);
    assert_eq!(router_summary.counts, patch.target_counts);
    let router_manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(slot_dir.join("router/manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        router_manifest["root_hash"],
        scootie_router_format::hex(&router_summary.root_hash)
    );
    assert_eq!(router_manifest["config_hash"], "cfg-hash");
    assert_eq!(router_manifest["input_hash"], "in-hash");

    let manifest = read_slot_json(&store);
    assert_eq!(manifest["version"], "v-c");
    assert_eq!(manifest["region"], "bb");
    assert_eq!(
        manifest["root"],
        scootie_router_format::hex(&patch.target_root)
    );
    assert_eq!(
        manifest["tile_root"],
        scootie_router_format::hex(&patch.tile_root)
    );
    assert_eq!(
        manifest["router_root"],
        scootie_router_format::hex(&patch.router_root)
    );
    assert_eq!(
        manifest["geocoder_root"],
        scootie_router_format::hex(&patch.geocoder_root)
    );
    assert_eq!(
        manifest["geocoder_pack"]["root"],
        scootie_router_format::hex(&expected_summary.root_hash)
    );
    assert_eq!(
        manifest["geocoder_pack"]["sha256"],
        scootie_router_format::hex(&expected_summary.file_sha256)
    );
    assert_eq!(
        manifest["geocoder_pack"]["index_sha256"],
        scootie_router_format::hex(&expected_summary.index_sha256)
    );
    assert_eq!(manifest["geocoder_pack"]["len"], expected_summary.file_len);
    let summary = read_slot_summary_json(&slot_dir);
    assert_eq!(summary["version"], "v-c");
    assert_eq!(
        summary["root"],
        scootie_router_format::hex(&patch.target_root)
    );
    assert_eq!(
        summary["tile_root"],
        scootie_router_format::hex(&patch.tile_root)
    );
    assert_eq!(
        summary["router_root"],
        scootie_router_format::hex(&patch.router_root)
    );
    assert_eq!(
        summary["geocoder_root"],
        scootie_router_format::hex(&patch.geocoder_root)
    );
    assert_eq!(
        summary["metadata_sha256"],
        scootie_router_format::hex(&patch.metadata_sha256)
    );
    assert_eq!(
        summary["router_records_root"],
        scootie_router_format::hex(&patch.router_records_root)
    );
    assert_eq!(
        summary["router_pack_sha256"],
        scootie_router_format::hex(&patch.router_pack_sha256)
    );
    assert_eq!(summary["geocoder_bin_len"], patch.geocoder_bin_len);
    assert_eq!(
        summary["geocoder_bin_sha256"],
        scootie_router_format::hex(&patch.geocoder_bin_sha256)
    );
    assert_eq!(
        summary["geocoder_pack"]["root"],
        scootie_router_format::hex(&patch.geocoder_pack_root)
    );
    assert_eq!(summary["tiles_count"], patch.tiles_count);
    assert_eq!(summary["router_chunks_count"], patch.router_chunks_count);
    assert_eq!(
        summary["geocoder_chunks_count"],
        patch.geocoder_chunks_count
    );
    assert_eq!(store.status().unwrap().unwrap().version, "v-c");
    assert_eq!(store.status().unwrap().unwrap().slot, stats.slot);

    let noop = build_patch_between(
        patch.target_root,
        &records_c,
        &tiles_new,
        &geocoder_c,
        &records_c,
        &tiles_new,
        &geocoder_c,
        &metadata_c,
        "bb",
        "v-c",
    );
    let noop_bytes = encode_v4_patch(&noop, &records_c, &tiles_new, &geocoder_c);
    let noop_path = dir.path().join("noop-v4.patch");
    std::fs::write(&noop_path, &noop_bytes).unwrap();
    let again = store.update(noop_path.to_str().unwrap()).unwrap();
    assert!(again.up_to_date);
    assert_eq!(again.slot, stats.slot);
    assert_eq!(again.target_version, "v-c");
    assert_eq!(again.fetched_bytes, noop_bytes.len() as u64);
}

#[test]
fn patch_v4_rowgeo_pack_target_uses_pack_component_root() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let container_c = dir.path().join("c.scootiemap");
    let records_a = records_for("Road 37");
    let records_c = records_for("North Avenue 37");
    let tiles_old = tiles_v4_old();
    let tiles_new = tiles_v4_new();
    let geocoder_a = pack_smgc("Town", "Main Street");
    let geocoder_c = pack_smgc("Town", "Main STREET");
    let summary_a =
        build_rowgeo_container(&container_a, "v-a", &tiles_old, &records_a, &geocoder_a);
    let summary_c =
        build_rowgeo_container(&container_c, "v-c", &tiles_new, &records_c, &geocoder_c);
    assert_eq!(summary_c.geocoder_chunks_count, 1);
    let store = Store::new(&active);
    let installed = store.install(&container_a).unwrap();

    let mut patch = build_patch_between(
        summary_a.root,
        &records_a,
        &tiles_old,
        &geocoder_a,
        &records_c,
        &tiles_new,
        &geocoder_c,
        &metadata("v-c"),
        "bb",
        "v-c",
    );
    patch.geocoder_chunks_count = summary_c.geocoder_chunks_count;
    patch.geocoder_root = summary_c.geocoder_root;
    patch.target_root = summary_c.root;
    let patch_bytes = encode_v4_patch(&patch, &records_c, &tiles_old, &geocoder_a);
    let patch_path = dir.path().join("a-to-c-pack-root-v4.patch");
    std::fs::write(&patch_path, &patch_bytes).unwrap();
    let stats = store.update(patch_path.to_str().unwrap()).unwrap();
    assert_eq!(
        stats.target_root,
        scootie_router_format::hex(&summary_c.root)
    );
    let slot_c = active.join(&stats.slot);
    let manifest = read_slot_json(&store);
    assert_eq!(
        manifest["geocoder_root"],
        scootie_router_format::hex(&summary_c.geocoder_root)
    );
    let summary = read_slot_summary_json(&slot_c);
    assert_eq!(summary["root"], scootie_router_format::hex(&summary_c.root));
    assert_eq!(
        summary["geocoder_root"],
        scootie_router_format::hex(&summary_c.geocoder_root)
    );
    assert_eq!(summary["geocoder_chunks_count"], 1);
    assert_eq!(
        std::fs::read(slot_c.join("geocoder.pack")).unwrap(),
        geocoder_pack::encode_smgc_v1_to_pack(&geocoder_c).unwrap()
    );

    let rolled = store.rollback().unwrap();
    assert_eq!(rolled.slot, installed.slot);
    let rolled_c = store.rollback().unwrap();
    assert_eq!(rolled_c.slot, stats.slot);
    assert_eq!(rolled_c.root, scootie_router_format::hex(&summary_c.root));
}

#[test]
fn patch_v4_next_patch_and_rollback_validate() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let records_a = records_for("Road 37");
    let records_c = records_for("North Avenue 37");
    let tiles_old = tiles_v4_old();
    let tiles_new = tiles_v4_new();
    let geocoder_a = pack_smgc("Town", "Main Street");
    let geocoder_c = pack_smgc("Town", "Main STREET");
    let summary_a =
        build_rowgeo_container(&container_a, "v-a", &tiles_old, &records_a, &geocoder_a);
    let store = Store::new(&active);
    let installed = store.install(&container_a).unwrap();

    let metadata_c = metadata("v-c");
    let patch_c = build_patch_between(
        summary_a.root,
        &records_a,
        &tiles_old,
        &geocoder_a,
        &records_c,
        &tiles_new,
        &geocoder_c,
        &metadata_c,
        "bb",
        "v-c",
    );
    let patch_c_bytes = encode_v4_patch(&patch_c, &records_c, &tiles_old, &geocoder_a);
    let patch_c_path = dir.path().join("a-to-c-v4.patch");
    std::fs::write(&patch_c_path, &patch_c_bytes).unwrap();
    let stats_c = store.update(patch_c_path.to_str().unwrap()).unwrap();
    assert_eq!(
        stats_c.target_root,
        scootie_router_format::hex(&patch_c.target_root)
    );
    let slot_c = active.join(&stats_c.slot);

    let mut records_d = records_for("East Avenue 37");
    records_d.push(
        NameRecord {
            text: "Extra Road".to_string(),
        }
        .raw(999),
    );
    let mut tiles_d = tiles_new.clone();
    tiles_d
        .iter_mut()
        .find(|(k, _)| *k == key(6, 1, 1))
        .unwrap()
        .1 = b"v-d road tile repeated repeated repeated road ".repeat(80);
    let geocoder_d = pack_smgc("Town", "Main street");
    let metadata_d = metadata("v-d");
    let patch_d = build_patch_between(
        patch_c.target_root,
        &records_c,
        &tiles_new,
        &geocoder_c,
        &records_d,
        &tiles_d,
        &geocoder_d,
        &metadata_d,
        "bb",
        "v-d",
    );
    let patch_d_bytes = encode_v4_patch(&patch_d, &records_d, &tiles_new, &geocoder_c);
    let patch_d_path = dir.path().join("c-to-d-v4.patch");
    std::fs::write(&patch_d_path, &patch_d_bytes).unwrap();
    let stats_d = store.update(patch_d_path.to_str().unwrap()).unwrap();
    assert_eq!(
        stats_d.target_root,
        scootie_router_format::hex(&patch_d.target_root)
    );
    assert_eq!(
        previous_slot(&active).as_deref(),
        Some(stats_c.slot.as_str())
    );
    assert_eq!(store.status().unwrap().unwrap().version, "v-d");
    let slot_d = active.join(&stats_d.slot);
    let mut expected_tiles_d = tiles_d.clone();
    expected_tiles_d.sort_by_key(|(k, _)| *k);
    assert_eq!(
        read_tiles(&slot_d.join("map.mbtiles")).unwrap(),
        expected_tiles_d
    );
    assert_eq!(
        std::fs::read(slot_d.join("geocoder.bin")).unwrap(),
        geocoder_d
    );
    assert_eq!(
        std::fs::read(slot_d.join("geocoder.pack")).unwrap(),
        geocoder_pack::encode_smgc_v1_to_pack(&geocoder_d).unwrap()
    );

    let rolled_c = store.rollback().unwrap();
    assert_eq!(rolled_c.slot, stats_c.slot);
    assert_eq!(rolled_c.version, "v-c");
    let mut expected_tiles_c = tiles_new.clone();
    expected_tiles_c.sort_by_key(|(k, _)| *k);
    assert_eq!(
        read_tiles(&slot_c.join("map.mbtiles")).unwrap(),
        expected_tiles_c
    );
    assert_eq!(
        std::fs::read(slot_c.join("metadata.bin")).unwrap(),
        metadata_c
    );
    assert_eq!(
        std::fs::read(slot_c.join("geocoder.bin")).unwrap(),
        geocoder_c
    );
    assert_eq!(
        std::fs::read(slot_c.join("geocoder.pack")).unwrap(),
        geocoder_pack::encode_smgc_v1_to_pack(&geocoder_c).unwrap()
    );
    let c_pack = std::fs::read(slot_c.join("router/base.pack")).unwrap();
    let (c_records, _) = row::decode_row_pack(&c_pack).unwrap();
    let mut expected_c_records = records_c.clone();
    sort_records(&mut expected_c_records);
    assert_eq!(c_records, expected_c_records);
    let summary_c = read_slot_summary_json(&slot_c);
    assert_eq!(
        summary_c["root"],
        scootie_router_format::hex(&patch_c.target_root)
    );
    assert_eq!(summary_c["version"], "v-c");

    let rolled_d = store.rollback().unwrap();
    assert_eq!(rolled_d.slot, stats_d.slot);
    assert_eq!(rolled_d.version, "v-d");
    assert_eq!(store.status().unwrap().unwrap().version, "v-d");
    let summary_d = read_slot_summary_json(&slot_d);
    assert_eq!(
        summary_d["root"],
        scootie_router_format::hex(&patch_d.target_root)
    );
    assert_eq!(summary_d["version"], "v-d");
    assert_ne!(installed.slot, stats_c.slot);

    let pack_path = slot_c.join("geocoder.pack");
    let mut bad_pack = std::fs::read(&pack_path).unwrap();
    bad_pack[200] ^= 0x20;
    std::fs::write(&pack_path, &bad_pack).unwrap();
    assert!(store.rollback().is_err());
    assert_eq!(store.status().unwrap().unwrap().slot, stats_d.slot);
    assert_eq!(store.status().unwrap().unwrap().version, "v-d");
}

struct OversizePatchReader {
    prefix: Vec<u8>,
    len: u64,
}

impl RangeReader for OversizePatchReader {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        if offset >= self.prefix.len() as u64 {
            return Ok(0);
        }
        let start = offset as usize;
        let n = (self.prefix.len() - start).min(buf.len());
        buf[..n].copy_from_slice(&self.prefix[start..start + n]);
        Ok(n)
    }
}

#[test]
fn patch_v5_applies_router_xor() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let records_a = records_for("Road 37");
    let records_c = records_for("North Avenue 37");
    let tiles_old = tiles_v4_old();
    let tiles_new = tiles_v4_new();
    let geocoder_a = pack_smgc("Town", "Main Street");
    let geocoder_c = pack_smgc("Town", "Main STREET");
    let summary_a =
        build_rowgeo_container(&container_a, "v-a", &tiles_old, &records_a, &geocoder_a);
    let store = Store::new(&active);
    let installed = store.install(&container_a).unwrap();

    let metadata_c = metadata("v-c");
    let patch = build_patch_between(
        summary_a.root,
        &records_a,
        &tiles_old,
        &geocoder_a,
        &records_c,
        &tiles_new,
        &geocoder_c,
        &metadata_c,
        "bb",
        "v-c",
    );
    assert!(patch
        .puts
        .iter()
        .any(|record| record.kind == RecordKind::Name && record.key == 37));
    let patch_bytes = encode_v5_patch(&patch, &records_c, &records_a, &tiles_old, &geocoder_a);
    assert_eq!(&patch_bytes[..8], &patch::PATCH_MAGIC[..]);
    assert_eq!(patch_header_u32(&patch_bytes, 8), patch::PATCH_VERSION_V5);
    let flags = patch_header_u32(&patch_bytes, 12);
    assert_ne!(flags & patch::PATCH_FLAG_BODY_DEFLATE, 0);
    assert_ne!(flags & patch::PATCH_FLAG_TILE_CODEC, 0);
    assert_ne!(flags & patch::PATCH_FLAG_GEOCODER_XOR, 0);
    assert!(patch_header_u64(&patch_bytes, 578) > patch_header_u64(&patch_bytes, 586));

    let mut old_sorted = records_a.clone();
    sort_records(&mut old_sorted);
    let decoded = patch::decode_patch_with_base(&patch_bytes, &old_sorted).unwrap();
    let changed = decoded
        .puts
        .iter()
        .find(|record| record.kind == RecordKind::Name && record.key == 37)
        .unwrap();
    let expected_changed = records_c
        .iter()
        .find(|record| record.kind == RecordKind::Name && record.key == 37)
        .unwrap();
    assert_eq!(changed.payload, expected_changed.payload);

    let patch_path = dir.path().join("a-to-c-v5.patch");
    std::fs::write(&patch_path, &patch_bytes).unwrap();
    let stats = store.update(patch_path.to_str().unwrap()).unwrap();
    assert!(!stats.up_to_date);
    assert_eq!(stats.target_version, "v-c");
    assert_eq!(
        stats.target_root,
        scootie_router_format::hex(&patch.target_root)
    );
    assert_eq!(stats.fetched_bytes, patch_bytes.len() as u64);
    assert_ne!(stats.slot, installed.slot);
    let slot_dir = active.join(&stats.slot);
    let router_bytes = std::fs::read(slot_dir.join("router/base.pack")).unwrap();
    let (records, summary) = row::decode_row_pack(&router_bytes).unwrap();
    assert_eq!(summary.root_hash, patch.router_records_root);
    assert_eq!(summary.file_sha256, patch.router_pack_sha256);
    let mut expected = records_c;
    sort_records(&mut expected);
    assert_eq!(records, expected);
    assert_eq!(
        std::fs::read(slot_dir.join("geocoder.bin")).unwrap(),
        geocoder_c
    );
    assert_eq!(store.status().unwrap().unwrap().version, "v-c");
}

#[test]
fn patch_v4_failures_preserve_active_slot() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let records_a = records_for("Road 37");
    let records_c = records_for("North Avenue 37");
    let tiles_old = tiles_v4_old();
    let tiles_new = tiles_v4_new();
    let geocoder_a = pack_smgc("Town", "Main Street");
    let geocoder_c = pack_smgc("Town", "Main STREET");
    let summary_a =
        build_rowgeo_container(&container_a, "v-a", &tiles_old, &records_a, &geocoder_a);
    let store = Store::new(&active);
    let installed = store.install(&container_a).unwrap();
    let slot_dir = active.join(&installed.slot);
    let mbtiles_before = std::fs::read(slot_dir.join("map.mbtiles")).unwrap();
    let geocoder_before = std::fs::read(slot_dir.join("geocoder.bin")).unwrap();
    let geocoder_pack_before = std::fs::read(slot_dir.join("geocoder.pack")).unwrap();
    let router_before = std::fs::read(slot_dir.join("router/base.pack")).unwrap();
    let index_before = std::fs::read(slot_dir.join("index.bin")).unwrap();
    let manifest_before = std::fs::read(slot_dir.join("manifest.json")).unwrap();
    let assert_intact = |label: &str| {
        let status = store.status().unwrap().unwrap();
        assert_eq!(status.slot, installed.slot, "{label}");
        assert_eq!(status.version, "v-a", "{label}");
        assert_eq!(
            std::fs::read(slot_dir.join("map.mbtiles")).unwrap(),
            mbtiles_before,
            "{label}"
        );
        assert_eq!(
            std::fs::read(slot_dir.join("geocoder.bin")).unwrap(),
            geocoder_before,
            "{label}"
        );
        assert_eq!(
            std::fs::read(slot_dir.join("geocoder.pack")).unwrap(),
            geocoder_pack_before,
            "{label}"
        );
        assert_eq!(
            std::fs::read(slot_dir.join("router/base.pack")).unwrap(),
            router_before,
            "{label}"
        );
        assert_eq!(
            std::fs::read(slot_dir.join("index.bin")).unwrap(),
            index_before,
            "{label}"
        );
        assert_eq!(
            std::fs::read(slot_dir.join("manifest.json")).unwrap(),
            manifest_before,
            "{label}"
        );
        assert_eq!(previous_slot(&active), None, "{label}");
        let stages = std::fs::read_dir(&active)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".stage-"))
            .count();
        assert_eq!(stages, 0, "{label}");
    };

    let patch = build_patch_between(
        summary_a.root,
        &records_a,
        &tiles_old,
        &geocoder_a,
        &records_c,
        &tiles_new,
        &geocoder_c,
        &metadata("v-c"),
        "bb",
        "v-c",
    );
    let patch_bytes = encode_v4_patch(&patch, &records_c, &tiles_old, &geocoder_a);
    let patch_path = dir.path().join("good-v4.patch");
    std::fs::write(&patch_path, &patch_bytes).unwrap();

    let reader = scootie_mapstore::range::FileRangeReader::open(&patch_path).unwrap();
    let err = store
        .update_from_reader_with_sha(&reader, Some([0x5a; 32]))
        .unwrap_err();
    assert!(
        err.to_string().contains("SHA-256"),
        "unexpected error: {err}"
    );
    assert_intact("sha mismatch");

    let truncated_path = dir.path().join("truncated-v4.patch");
    std::fs::write(&truncated_path, &patch_bytes[..patch_bytes.len() / 2]).unwrap();
    assert!(store.update(truncated_path.to_str().unwrap()).is_err());
    assert_intact("truncated");

    let mut corrupt_body = patch_bytes.clone();
    let last = corrupt_body.len() - 1;
    corrupt_body[last] ^= 0x7f;
    let corrupt_path = dir.path().join("corrupt-body-v4.patch");
    std::fs::write(&corrupt_path, &corrupt_body).unwrap();
    assert!(store.update(corrupt_path.to_str().unwrap()).is_err());
    assert_intact("corrupt compressed body");

    let mut bad_len = patch_bytes.clone();
    let comp_len = patch_header_u64(&patch_bytes, 586);
    bad_len[586..594].copy_from_slice(&(comp_len + 1).to_le_bytes());
    let bad_len_path = dir.path().join("bad-comp-len-v4.patch");
    std::fs::write(&bad_len_path, &bad_len).unwrap();
    assert!(store.update(bad_len_path.to_str().unwrap()).is_err());
    assert_intact("body comp length mismatch");

    let mut huge_raw = patch_bytes.clone();
    huge_raw[578..586].copy_from_slice(&u64::MAX.to_le_bytes());
    let huge_raw_path = dir.path().join("huge-raw-len-v4.patch");
    std::fs::write(&huge_raw_path, &huge_raw).unwrap();
    assert!(store.update(huge_raw_path.to_str().unwrap()).is_err());
    assert_intact("body raw length out of bounds");

    let oversize = OversizePatchReader {
        prefix: patch_bytes[..32].to_vec(),
        len: 1024 * 1024 * 1024 + 1,
    };
    let err = store.update_from_reader(&oversize).unwrap_err();
    assert!(
        err.to_string().contains("exceeds bound"),
        "unexpected error: {err}"
    );
    assert_intact("oversize patch");

    let mut old_sorted = records_a.clone();
    sort_records(&mut old_sorted);
    let decoded = patch::decode_patch_with_base(&patch_bytes, &old_sorted).unwrap();

    let mut bad_source = decoded.clone();
    bad_source.source_root = Some([0x11; 32]);
    let bad_source_bytes = patch::encode_patch_v4(&bad_source).unwrap();
    let bad_source_path = dir.path().join("bad-source-v4.patch");
    std::fs::write(&bad_source_path, &bad_source_bytes).unwrap();
    assert!(store.update(bad_source_path.to_str().unwrap()).is_err());
    assert_intact("source root");

    let mut bad_tile = decoded.clone();
    let dict_tile = bad_tile
        .tile_patches
        .iter_mut()
        .find(|tile| tile.codec == patch::TILE_PUT_CODEC_DEFLATE_DICT)
        .unwrap();
    let tail = dict_tile.stored.len() - 1;
    dict_tile.stored[tail] ^= 0x7f;
    let bad_tile_bytes = patch::encode_patch_v4(&bad_tile).unwrap();
    let bad_tile_path = dir.path().join("bad-tile-v4.patch");
    std::fs::write(&bad_tile_path, &bad_tile_bytes).unwrap();
    assert!(store.update(bad_tile_path.to_str().unwrap()).is_err());
    assert_intact("tile dictionary decode");

    let mut missing_dict = decoded.clone();
    let mut ghost = missing_dict.tile_patches[0].clone();
    ghost.key = key(9, 9, 9);
    ghost.codec = patch::TILE_PUT_CODEC_DEFLATE_DICT;
    missing_dict.tile_patches.push(ghost);
    let missing_dict_bytes = patch::encode_patch_v4(&missing_dict).unwrap();
    let missing_dict_path = dir.path().join("missing-dict-v4.patch");
    std::fs::write(&missing_dict_path, &missing_dict_bytes).unwrap();
    assert!(store.update(missing_dict_path.to_str().unwrap()).is_err());
    assert_intact("missing old tile dictionary");

    let mut bad_geocoder = decoded.clone();
    let xor_row = bad_geocoder
        .geocoder_row_patches
        .iter_mut()
        .find(|row| row.mode == patch::GEOCODER_ROW_MODE_XOR)
        .unwrap();
    xor_row.data[0] ^= 0x01;
    let bad_geocoder_bytes = patch::encode_patch_v4(&bad_geocoder).unwrap();
    let bad_geocoder_path = dir.path().join("bad-geocoder-v4.patch");
    std::fs::write(&bad_geocoder_path, &bad_geocoder_bytes).unwrap();
    assert!(store.update(bad_geocoder_path.to_str().unwrap()).is_err());
    assert_intact("geocoder XOR tamper");

    let mut missing_delete = decoded.clone();
    missing_delete.tile_deletes.push(key(20, 0, 0));
    let missing_delete_bytes = patch::encode_patch_v4(&missing_delete).unwrap();
    let missing_delete_path = dir.path().join("missing-delete-v4.patch");
    std::fs::write(&missing_delete_path, &missing_delete_bytes).unwrap();
    assert!(store.update(missing_delete_path.to_str().unwrap()).is_err());
    assert_intact("missing tile delete");
}

#[test]
fn ble_service_applies_v4_patch_with_retries_and_out_of_order_frames() {
    let dir = tempfile::tempdir().unwrap();
    let active = fresh_active(&dir);
    let container_a = dir.path().join("a.scootiemap");
    let records_a = records_for("Road 37");
    let records_c = records_for("North Avenue 37");
    let tiles_old = tiles_v4_old();
    let mut tiles_new = tiles_v4_new();
    tiles_new.push((key(6, 1, 6), patterned(400 * 1024, 0xfeed_beef_1234_5678)));
    let geocoder_a = pack_smgc("Town", "Main Street");
    let geocoder_c = pack_smgc("Town", "Main STREET");
    let summary_a =
        build_rowgeo_container(&container_a, "v-a", &tiles_old, &records_a, &geocoder_a);
    let store = Store::new(&active);
    let installed = store.install(&container_a).unwrap();

    let patch = build_patch_between(
        summary_a.root,
        &records_a,
        &tiles_old,
        &geocoder_a,
        &records_c,
        &tiles_new,
        &geocoder_c,
        &metadata("v-c"),
        "bb",
        "v-c",
    );
    let patch_bytes = encode_v4_patch(&patch, &records_c, &tiles_old, &geocoder_a);
    assert!(patch_bytes.len() > scootie_mapstore::ble::REQUEST_CHUNK_LEN as usize);

    let socket = start_test_bus(dir.path());
    let mut controller = Client::connect(&socket).unwrap();
    open_map_session(&mut controller, "v-c", &patch_bytes);
    let phone = PhoneServer::spawn_with_drop(socket.clone(), patch_bytes.clone(), true, false, 1);
    let mut service = MapService::connect(&socket, &active)
        .unwrap()
        .with_reader_timeout(Duration::from_millis(150))
        .with_reader_retries(3);
    controller
        .queue_send(Q_UPDATE_MAP, b"range-session:open:v-c")
        .unwrap();
    let outcome = service
        .process_next(Duration::from_secs(20))
        .unwrap()
        .unwrap();
    let stats = match outcome {
        ServiceOutcome::Updated(stats) => stats,
        other => panic!("unexpected service outcome: {other:?}"),
    };
    assert!(!stats.up_to_date);
    assert_eq!(stats.target_version, "v-c");
    assert_eq!(
        stats.target_root,
        scootie_router_format::hex(&patch.target_root)
    );
    assert_eq!(stats.fetched_bytes, patch_bytes.len() as u64);
    assert_ne!(stats.slot, installed.slot);
    assert_eq!(store.status().unwrap().unwrap().version, "v-c");
    let mut expected_tiles = tiles_new;
    expected_tiles.sort_by_key(|(k, _)| *k);
    assert_eq!(
        read_tiles(&active.join("current/map.mbtiles")).unwrap(),
        expected_tiles
    );
    assert_eq!(
        std::fs::read(active.join("current/geocoder.bin")).unwrap(),
        geocoder_c
    );
    assert_eq!(
        std::fs::read(active.join("current/geocoder.pack")).unwrap(),
        geocoder_pack::encode_smgc_v1_to_pack(&geocoder_c).unwrap()
    );
    let router_manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(active.join("current/router/manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        router_manifest["root_hash"],
        scootie_router_format::hex(&patch.router_records_root)
    );
    assert_eq!(ota_field(&mut controller, "status"), "success");
    assert_eq!(ota_field(&mut controller, "update-version"), "v-c");
    assert_eq!(
        ota_field(&mut controller, "fetched"),
        patch_bytes.len().to_string()
    );
    assert_eq!(ota_field(&mut controller, "download-progress"), "100");
    assert_eq!(ota_field(&mut controller, "error-message"), "");

    let requests = phone.requests();
    assert!(!requests.is_empty());
    assert!(requests.iter().all(|(offset, len)| *len > 0
        && *len <= scootie_mapstore::ble::REQUEST_CHUNK_LEN
        && offset + u64::from(*len) <= patch_bytes.len() as u64));
    assert!(requests.len() >= 3);
    assert!(requests
        .iter()
        .any(|(_, len)| *len == scootie_mapstore::ble::REQUEST_CHUNK_LEN));
    assert!(requests
        .iter()
        .skip(1)
        .any(|request| *request == requests[0]));
    phone.stop();
}
