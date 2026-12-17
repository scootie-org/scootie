use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use scootie_mapstore::mbtiles::{metadata_rows, read_tiles};
use scootie_mapstore::slot::previous_slot;
use scootie_mapstore::Store;
use scootie_router_format::geocoder_pack;
use scootie_router_format::patch::{self, Patch, PatchV4Options};
use scootie_router_format::row;
use scootie_router_format::scootiemap::{read_index_file, read_scootiemap, DecodedImage};
use scootie_router_format::tiles::TileKey;
use scootie_router_format::{sha256, PackSummary, RawRecord};

const MARCH_PATH: &str = "/tmp/bb-march-rowgeo.scootiemap";
const LATEST_PATH: &str = "/tmp/bb-latest-rowgeo.scootiemap";

struct DecodedRouter {
    records: Vec<RawRecord>,
    pack: Vec<u8>,
    summary: PackSummary,
}

fn decode_router(decoded: &DecodedImage) -> DecodedRouter {
    assert_eq!(decoded.router_chunks.len(), 1);
    let chunk = &decoded.router_chunks[0];
    assert_eq!(chunk.codec, scootie_router_format::scootiemap::CODEC_RAW);
    assert_eq!(chunk.bytes.len() as u32, chunk.raw_len);
    let (records, summary) = row::decode_row_pack(&chunk.bytes).unwrap();
    assert_eq!(summary.file_sha256, sha256(&chunk.bytes));
    DecodedRouter {
        records,
        pack: chunk.bytes.clone(),
        summary,
    }
}

fn tile_digests(
    tiles: &[scootie_router_format::scootiemap::TileBlob],
) -> BTreeMap<TileKey, [u8; 32]> {
    tiles
        .iter()
        .map(|tile| (tile.key, sha256(&tile.bytes)))
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn build_patch_between_decoded(
    old: &DecodedImage,
    old_router: &DecodedRouter,
    new: &DecodedImage,
    new_router: &DecodedRouter,
    new_pack: &[u8],
    new_bin: &[u8],
    version: &str,
    metadata: &[u8],
) -> Patch {
    let mut patch = patch::diff_patch(
        &old_router.records,
        &new_router.records,
        &new.region,
        version,
    )
    .unwrap();
    assert_eq!(patch.router_records_root, new_router.summary.root_hash);
    assert_eq!(patch.router_pack_sha256, new_router.summary.file_sha256);
    assert_eq!(patch.target_counts, new_router.summary.counts);
    patch.source_root = Some(old.summary.root);
    patch.source_records_root = Some(old_router.summary.root_hash);
    let router_chunk = &new.router_chunks[0];
    assert_eq!(
        router_chunk.codec,
        scootie_router_format::scootiemap::CODEC_RAW
    );
    patch.router_chunks_count = 1;
    patch.router_chunk_id = router_chunk.id;
    patch.router_chunk_section = router_chunk.section;
    patch.router_chunk_ordinal = router_chunk.ordinal;
    patch.router_chunk_codec = router_chunk.codec;
    patch.router_root = new.summary.router_root;

    let old_tile_digests = tile_digests(&old.tiles);
    let new_tile_digests = tile_digests(&new.tiles);
    patch.tile_puts = new
        .tiles
        .iter()
        .filter(|tile| old_tile_digests.get(&tile.key) != new_tile_digests.get(&tile.key))
        .map(|tile| (tile.key, tile.bytes.clone()))
        .collect();
    patch.tile_deletes = old_tile_digests
        .keys()
        .filter(|key| !new_tile_digests.contains_key(*key))
        .copied()
        .collect();
    patch.tiles_count = new_tile_digests.len() as u64;
    patch.tile_root = new.summary.tile_root;

    let old_pack = old
        .geocoder_pack
        .as_ref()
        .expect("old rowgeo geocoder pack");
    patch::populate_geocoder_pack_patch(&mut patch, old_pack, new_pack).unwrap();
    patch.geocoder_chunks_count = new.summary.geocoder_chunks_count;
    patch.geocoder_bin_len = new_bin.len() as u64;
    patch.geocoder_bin_sha256 = sha256(new_bin);
    patch.geocoder_root = new.summary.geocoder_root;

    patch.metadata = metadata.to_vec();
    patch.metadata_sha256 = sha256(metadata);
    if version == new.version && metadata == new.metadata {
        patch.target_root = new.summary.root;
    } else {
        patch.target_root = scootie_router_format::scootiemap::compute_image_root_from_parts(
            &patch.tile_root,
            &patch.router_root,
            &patch.geocoder_root,
            &patch.metadata_sha256,
            &patch.region,
            version,
        )
        .unwrap();
    }
    patch
}

fn encode_v4(patch: &Patch, target_records: &[RawRecord], old: &DecodedImage) -> Vec<u8> {
    let ctx = row::RowRefContext::from_records(target_records);
    let needed: HashSet<TileKey> = patch.tile_puts.iter().map(|(key, _)| *key).collect();
    let old_tiles: BTreeMap<TileKey, Vec<u8>> = old
        .tiles
        .iter()
        .filter(|tile| needed.contains(&tile.key))
        .map(|tile| (tile.key, tile.bytes.clone()))
        .collect();
    let old_pack = old
        .geocoder_pack
        .as_ref()
        .expect("old rowgeo geocoder pack");
    let opts = PatchV4Options {
        old_tiles: Some(&old_tiles),
        old_geocoder_pack: Some(old_pack),
        geocoder_xor: true,
        ..PatchV4Options::default()
    };
    patch::encode_patch_v4_with_options(patch, Some(&ctx), &opts).unwrap()
}

fn read_manifest(active: &Path) -> serde_json::Value {
    let text = std::fs::read_to_string(active.join("current/manifest.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn read_slot_summary(slot_dir: &Path) -> serde_json::Value {
    let bytes = std::fs::read(slot_dir.join("index.bin")).unwrap();
    assert!(bytes.starts_with(b"SCSLOT01"));
    serde_json::from_slice(&bytes[8..]).unwrap()
}

fn verify_slot(
    slot_dir: &Path,
    decoded: &DecodedImage,
    router: &DecodedRouter,
    patch: Option<&Patch>,
) {
    let mut expected_tiles = decoded.tiles.clone();
    expected_tiles.sort_by_key(|tile| tile.key);
    let expected_tiles: Vec<(TileKey, Vec<u8>)> = expected_tiles
        .into_iter()
        .map(|tile| (tile.key, tile.bytes))
        .collect();
    assert_eq!(
        read_tiles(&slot_dir.join("map.mbtiles")).unwrap(),
        expected_tiles
    );
    let conn = rusqlite::Connection::open(slot_dir.join("map.mbtiles")).unwrap();
    let mut stmt = conn
        .prepare("SELECT name, value FROM metadata ORDER BY name")
        .unwrap();
    let mut actual_meta: Vec<(String, Option<String>)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    actual_meta.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(actual_meta, metadata_rows(&decoded.metadata));
    drop(stmt);
    drop(conn);

    let slot_pack = std::fs::read(slot_dir.join("router/base.pack")).unwrap();
    assert_eq!(slot_pack, router.pack);
    let slot_summary = row::row_pack_summary(&slot_pack).unwrap();
    assert_eq!(slot_summary.root_hash, router.summary.root_hash);
    assert_eq!(slot_summary.file_sha256, router.summary.file_sha256);
    assert_eq!(slot_summary.counts, router.summary.counts);

    let expected_pack = decoded.geocoder_pack.as_ref().unwrap();
    let expected_pack_summary = geocoder_pack::geocoder_pack_summary(expected_pack).unwrap();
    assert_eq!(
        std::fs::read(slot_dir.join("geocoder.pack")).unwrap(),
        *expected_pack
    );
    assert_eq!(
        std::fs::read(slot_dir.join("geocoder.bin")).unwrap(),
        decoded.geocoder_bin
    );
    assert_eq!(
        geocoder_pack::materialize_smgc_v1(expected_pack).unwrap(),
        decoded.geocoder_bin
    );
    assert_eq!(
        std::fs::read(slot_dir.join("metadata.bin")).unwrap(),
        decoded.metadata
    );

    let manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(slot_dir.join("manifest.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["version"], decoded.version);
    assert_eq!(manifest["region"], decoded.region);
    assert_eq!(
        manifest["root"],
        scootie_router_format::hex(&decoded.summary.root)
    );
    assert_eq!(
        manifest["tile_root"],
        scootie_router_format::hex(&decoded.summary.tile_root)
    );
    assert_eq!(
        manifest["router_root"],
        scootie_router_format::hex(&decoded.summary.router_root)
    );
    assert_eq!(
        manifest["geocoder_root"],
        scootie_router_format::hex(&decoded.summary.geocoder_root)
    );
    assert_eq!(
        manifest["geocoder_pack"]["root"],
        scootie_router_format::hex(&expected_pack_summary.root_hash)
    );
    assert_eq!(
        manifest["geocoder_pack"]["sha256"],
        scootie_router_format::hex(&expected_pack_summary.file_sha256)
    );
    assert_eq!(
        manifest["geocoder_pack"]["index_sha256"],
        scootie_router_format::hex(&expected_pack_summary.index_sha256)
    );
    assert_eq!(
        manifest["geocoder_pack"]["len"],
        expected_pack_summary.file_len
    );

    let index_bytes = std::fs::read(slot_dir.join("index.bin")).unwrap();
    if index_bytes.starts_with(b"SCMIDX03") {
        let index = read_index_file(&slot_dir.join("index.bin")).unwrap();
        let header = &index.header;
        assert_eq!(header.version, decoded.version);
        assert_eq!(header.region, decoded.region);
        assert_eq!(header.index_root, decoded.summary.root);
        assert_eq!(header.tile_root, decoded.summary.tile_root);
        assert_eq!(header.router_root, decoded.summary.router_root);
        assert_eq!(header.geocoder_root, decoded.summary.geocoder_root);
        assert_eq!(header.metadata_sha256, sha256(&decoded.metadata));
        assert_eq!(header.geocoder_bin_len, decoded.geocoder_bin.len() as u64);
        assert_eq!(header.geocoder_bin_sha256, sha256(&decoded.geocoder_bin));
        assert_eq!(header.tiles_count, decoded.tiles.len() as u64);
        assert_eq!(
            header.geocoder_chunks_count,
            decoded.summary.geocoder_chunks_count
        );
        if let Some(patch) = patch {
            assert_eq!(header.index_root, patch.target_root);
            assert_eq!(header.tiles_count, patch.tiles_count);
            assert_eq!(header.metadata_sha256, patch.metadata_sha256);
        }
    } else {
        assert!(index_bytes.starts_with(b"SCSLOT01"));
        let summary: serde_json::Value = serde_json::from_slice(&index_bytes[8..]).unwrap();
        assert_eq!(summary["version"], decoded.version);
        assert_eq!(
            summary["root"],
            scootie_router_format::hex(&decoded.summary.root)
        );
        assert_eq!(
            summary["tile_root"],
            scootie_router_format::hex(&decoded.summary.tile_root)
        );
        assert_eq!(
            summary["router_root"],
            scootie_router_format::hex(&decoded.summary.router_root)
        );
        assert_eq!(
            summary["geocoder_root"],
            scootie_router_format::hex(&decoded.summary.geocoder_root)
        );
        assert_eq!(
            summary["metadata_sha256"],
            scootie_router_format::hex(&sha256(&decoded.metadata))
        );
        assert_eq!(
            summary["router_records_root"],
            scootie_router_format::hex(&router.summary.root_hash)
        );
        assert_eq!(
            summary["router_pack_sha256"],
            scootie_router_format::hex(&router.summary.file_sha256)
        );
        assert_eq!(summary["geocoder_bin_len"], decoded.geocoder_bin.len());
        assert_eq!(
            summary["geocoder_bin_sha256"],
            scootie_router_format::hex(&sha256(&decoded.geocoder_bin))
        );
        assert_eq!(
            summary["geocoder_pack"]["root"],
            scootie_router_format::hex(&expected_pack_summary.root_hash)
        );
        assert_eq!(summary["tiles_count"], decoded.tiles.len());
        if let Some(patch) = patch {
            assert_eq!(
                summary["root"],
                scootie_router_format::hex(&patch.target_root)
            );
            assert_eq!(summary["tiles_count"], patch.tiles_count);
            assert_eq!(
                summary["geocoder_pack"]["root"],
                scootie_router_format::hex(&patch.geocoder_pack_root)
            );
        }
    }
    let router_manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(slot_dir.join("router/manifest.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        router_manifest["root_hash"],
        scootie_router_format::hex(&router.summary.root_hash)
    );
}

fn container_path(env: &str, default: &str) -> PathBuf {
    std::env::var(env)
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(default))
}

#[test]
#[ignore = "requires /tmp/bb-march-rowgeo.scootiemap and /tmp/bb-latest-rowgeo.scootiemap"]
fn real_rowgeo_v4_patch_next_patch_and_rollback() {
    let march_path = container_path("SCOOTIE_ROWGEO_MARCH", MARCH_PATH);
    let latest_path = container_path("SCOOTIE_ROWGEO_LATEST", LATEST_PATH);
    let start = std::time::Instant::now();
    let old = read_scootiemap(&march_path).unwrap();
    let new = read_scootiemap(&latest_path).unwrap();
    let old_router = decode_router(&old);
    let new_router = decode_router(&new);
    eprintln!(
        "decoded real containers in {:?}: tiles {}->{} router_records {}->{}",
        start.elapsed(),
        old.tiles.len(),
        new.tiles.len(),
        old_router.records.len(),
        new_router.records.len()
    );

    let patch_start = std::time::Instant::now();
    let new_pack = new.geocoder_pack.as_ref().unwrap();
    let patch = build_patch_between_decoded(
        &old,
        &old_router,
        &new,
        &new_router,
        new_pack,
        &new.geocoder_bin,
        &new.version,
        &new.metadata,
    );
    let patch_bytes = encode_v4(&patch, &new_router.records, &old);
    assert_eq!(patch_header_u32(&patch_bytes, 8), patch::PATCH_VERSION_V4);
    let flags = patch_header_u32(&patch_bytes, 12);
    assert_ne!(flags & patch::PATCH_FLAG_BODY_DEFLATE, 0);
    assert_ne!(flags & patch::PATCH_FLAG_TILE_CODEC, 0);
    let body_raw = patch_header_u64(&patch_bytes, 578);
    let body_comp = patch_header_u64(&patch_bytes, 586);
    assert!(body_raw > body_comp);
    eprintln!(
        "built v4 patch in {:?}: bytes={} body_raw={} body_comp={} router_puts={} deletes={} tile_puts={} tile_deletes={} geocoder_row_patches={} geocoder_deletes={} flags=0x{:x}",
        patch_start.elapsed(),
        patch_bytes.len(),
        body_raw,
        body_comp,
        patch.puts.len(),
        patch.deletes.len(),
        patch.tile_puts.len(),
        patch.tile_deletes.len(),
        patch.geocoder_puts.len(),
        patch.geocoder_deletes.len(),
        flags
    );
    let decoded_patch = patch::decode_patch_with_base(&patch_bytes, &old_router.records).unwrap();
    assert!(decoded_patch.tile_puts.is_empty());
    assert_eq!(decoded_patch.tile_patches.len(), patch.tile_puts.len());
    assert!(!decoded_patch.tile_patches.is_empty());
    let codecs: HashSet<u8> = decoded_patch
        .tile_patches
        .iter()
        .map(|tile| tile.codec)
        .collect();
    eprintln!("real patch tile codecs present: {codecs:?}");

    let dir = tempfile::tempdir().unwrap();
    let active = dir.path().join("active");
    let store = Store::new(&active);
    let install_start = std::time::Instant::now();
    let installed = store.install(&march_path).unwrap();
    assert_eq!(
        installed.root_hex,
        scootie_router_format::hex(&old.summary.root)
    );
    assert_eq!(read_manifest(&active)["version"], old.version.as_str());
    eprintln!("installed march slot in {:?}", install_start.elapsed());

    let patch_path = dir.path().join("march-to-latest-v4.patch");
    std::fs::write(&patch_path, &patch_bytes).unwrap();
    let update_start = std::time::Instant::now();
    let reader = scootie_mapstore::range::FileRangeReader::open(&patch_path).unwrap();
    let stats = store
        .update_from_reader_with_sha(&reader, Some(sha256(&patch_bytes)))
        .unwrap();
    assert!(!stats.up_to_date);
    assert_eq!(stats.target_version, new.version);
    assert_eq!(
        stats.target_root,
        scootie_router_format::hex(&new.summary.root)
    );
    assert_eq!(stats.fetched_bytes, patch_bytes.len() as u64);
    assert_ne!(stats.slot, installed.slot);
    let old_tile_digests = tile_digests(&old.tiles);
    let new_tile_digests = tile_digests(&new.tiles);
    let expected_changed = old_tile_digests
        .iter()
        .filter(|(key, digest)| {
            new_tile_digests
                .get(*key)
                .is_some_and(|new_digest| new_digest != *digest)
        })
        .count() as u64;
    let expected_added = new_tile_digests
        .keys()
        .filter(|key| !old_tile_digests.contains_key(*key))
        .count() as u64;
    let expected_removed = old_tile_digests
        .keys()
        .filter(|key| !new_tile_digests.contains_key(*key))
        .count() as u64;
    let expected_unchanged = old_tile_digests
        .iter()
        .filter(|(key, digest)| new_tile_digests.get(*key) == Some(*digest))
        .count() as u64;
    assert_eq!(stats.tiles_changed, expected_changed);
    assert_eq!(stats.tiles_added, expected_added);
    assert_eq!(stats.tiles_removed, expected_removed);
    assert_eq!(stats.tiles_unchanged, expected_unchanged);
    assert_eq!(stats.router_chunks_fetched, 1);
    assert_eq!(stats.router_chunks_reused, 0);
    assert_eq!(
        stats.geocoder_chunks_reused + stats.geocoder_chunks_fetched,
        patch.geocoder_chunks_count
    );
    let slot_latest = active.join(&stats.slot);
    verify_slot(&slot_latest, &new, &new_router, Some(&patch));
    assert_eq!(store.status().unwrap().unwrap().version, new.version);
    eprintln!("applied real v4 patch in {:?}", update_start.elapsed());

    let rolled_march = store.rollback().unwrap();
    assert_eq!(rolled_march.slot, installed.slot);
    assert_eq!(rolled_march.version, old.version);
    verify_slot(&active.join(&installed.slot), &old, &old_router, None);
    let rolled_latest = store.rollback().unwrap();
    assert_eq!(rolled_latest.slot, stats.slot);
    assert_eq!(rolled_latest.version, new.version);
    assert_eq!(
        read_manifest(&active)["root"],
        scootie_router_format::hex(&new.summary.root)
    );
    assert_eq!(
        read_slot_summary(&slot_latest)["root"],
        scootie_router_format::hex(&new.summary.root)
    );

    let next_version = "latest-v4-next";
    let next_metadata = br#"{"region":"berlin_brandenburg","version":"latest-v4-next","note":"v4 next patch test"}"#.to_vec();
    let next_patch = build_patch_between_decoded(
        &new,
        &new_router,
        &new,
        &new_router,
        new_pack,
        &new.geocoder_bin,
        next_version,
        &next_metadata,
    );
    assert!(next_patch.puts.is_empty());
    assert!(next_patch.deletes.is_empty());
    assert!(next_patch.tile_puts.is_empty());
    assert!(next_patch.tile_deletes.is_empty());
    assert!(next_patch.geocoder_puts.is_empty());
    assert!(next_patch.geocoder_deletes.is_empty());
    let next_bytes = encode_v4(&next_patch, &new_router.records, &new);
    let next_path = dir.path().join("latest-next-v4.patch");
    std::fs::write(&next_path, &next_bytes).unwrap();
    let next_stats = store.update(next_path.to_str().unwrap()).unwrap();
    assert!(!next_stats.up_to_date);
    assert_eq!(next_stats.target_version, next_version);
    assert_eq!(
        next_stats.target_root,
        scootie_router_format::hex(&next_patch.target_root)
    );
    assert_eq!(previous_slot(&active).as_deref(), Some(stats.slot.as_str()));
    let slot_next = active.join(&next_stats.slot);
    assert_eq!(
        std::fs::read(slot_next.join("router/base.pack")).unwrap(),
        new_router.pack
    );
    assert_eq!(
        std::fs::read(slot_next.join("geocoder.pack")).unwrap(),
        *new_pack
    );
    assert_eq!(
        std::fs::read(slot_next.join("metadata.bin")).unwrap(),
        next_metadata
    );
    let next_summary = read_slot_summary(&slot_next);
    assert_eq!(next_summary["version"], next_version);
    assert_eq!(
        next_summary["root"],
        scootie_router_format::hex(&next_patch.target_root)
    );
    assert_eq!(
        next_summary["metadata_sha256"],
        scootie_router_format::hex(&sha256(&next_metadata))
    );
    let next_manifest = read_manifest(&active);
    assert_eq!(next_manifest["version"], next_version);
    assert_eq!(
        next_manifest["root"],
        scootie_router_format::hex(&next_patch.target_root)
    );
    assert_eq!(
        next_manifest["tile_root"],
        scootie_router_format::hex(&new.summary.tile_root)
    );
    assert_eq!(
        next_manifest["router_root"],
        scootie_router_format::hex(&new.summary.router_root)
    );
    assert_eq!(
        next_manifest["geocoder_root"],
        scootie_router_format::hex(&new.summary.geocoder_root)
    );
    let rolled_next_latest = store.rollback().unwrap();
    assert_eq!(rolled_next_latest.slot, stats.slot);
    assert_eq!(rolled_next_latest.version, new.version);
    assert_eq!(
        read_manifest(&active)["root"],
        scootie_router_format::hex(&new.summary.root)
    );
    assert_eq!(
        read_slot_summary(&slot_latest)["root"],
        scootie_router_format::hex(&new.summary.root)
    );
}

fn patch_header_u32(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn patch_header_u64(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}
