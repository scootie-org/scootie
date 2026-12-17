use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

use scootie_router_format::scootiemap::*;
use scootie_router_format::sha256;
use scootie_router_format::tiles::TileKey;

fn temp_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("scootiemap-test-{}-{name}.bin", std::process::id()))
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// Build a valid SMGC v1 geocoder from raw section payloads.
fn build_smgc(
    strings: &[u8],
    places: &[u8],
    aliases: &[u8],
    streets: &[u8],
    houses: &[u8],
) -> Vec<u8> {
    assert_eq!(places.len() % 32, 0);
    assert_eq!(aliases.len() % 16, 0);
    assert_eq!(streets.len() % 36, 0);
    let mut strings_padded = strings.to_vec();
    while !strings_padded.len().is_multiple_of(4) {
        strings_padded.push(0);
    }
    let strings_off = 64u32;
    let places_off = strings_off + strings_padded.len() as u32;
    let aliases_off = places_off + places.len() as u32;
    let streets_off = aliases_off + aliases.len() as u32;
    let houses_off = streets_off + streets.len() as u32;
    let mut payload = Vec::new();
    payload.extend_from_slice(&strings_padded);
    payload.extend_from_slice(places);
    payload.extend_from_slice(aliases);
    payload.extend_from_slice(streets);
    payload.extend_from_slice(houses);
    let crc = crc32_ieee(&payload);
    let mut out = Vec::with_capacity(64 + payload.len());
    out.extend_from_slice(b"SMGC");
    push_u32(&mut out, 1);
    push_u32(&mut out, 0);
    push_u32(&mut out, crc);
    push_u32(&mut out, (places.len() / 32) as u32);
    push_u32(&mut out, (aliases.len() / 16) as u32);
    push_u32(&mut out, (streets.len() / 36) as u32);
    push_u32(&mut out, 0); // address_count
    push_u32(&mut out, strings_off);
    push_u32(&mut out, strings.len() as u32);
    push_u32(&mut out, places_off);
    push_u32(&mut out, aliases_off);
    push_u32(&mut out, streets_off);
    push_u32(&mut out, houses_off);
    push_u32(&mut out, houses.len() as u32);
    push_u32(&mut out, 0); // reserved
    assert_eq!(out.len(), 64);
    out.extend_from_slice(&payload);
    out
}

fn sample_smgc() -> Vec<u8> {
    build_smgc(
        b"Berlin\0Scootieweg\0",
        &[0xABu8; 64],
        &[0xCDu8; 32],
        &[0xEFu8; 72],
        &[1, 2, 3, 4, 5],
    )
}

fn compress_raw(raw: &[u8]) -> Vec<u8> {
    zstd::stream::encode_all(raw, 3).unwrap()
}

fn router_chunk(id: u64, raw: &[u8]) -> ComponentChunk {
    let compressed = compress_raw(raw);
    let digest = sha256(&compressed);
    ComponentChunk::router(id, compressed, raw.len() as u32, digest)
}

fn sample_builder() -> ImageBuilder {
    ImageBuilder {
        region: "berlin-test".to_string(),
        version: "2026.03".to_string(),
        tiles: vec![
            TileBlob::new(TileKey::new(8, 2, 3), b"tile-8-2-3".to_vec()),
            TileBlob::new(TileKey::new(6, 1, 1), b"tile-6-1-1".to_vec()),
            TileBlob::new(TileKey::new(10, 100, 200), vec![0x5A; 20_000]),
            TileBlob::new(TileKey::new(9, 5, 6), b"tile-9-5-6".to_vec()),
            TileBlob::new(TileKey::new(8, 2, 4), Vec::new()),
        ],
        router_chunks: vec![
            router_chunk(
                42,
                b"router chunk forty-two payload repeated repeated repeated",
            ),
            router_chunk(1, b"router metadata chunk payload"),
            router_chunk(7, b"router chunk seven payload"),
        ],
        geocoder_bin: sample_smgc(),
        geocoder_pack: None,
        metadata: br#"{"region":"berlin-test","style":"basic"}"#.to_vec(),
    }
}

fn packable_smgc() -> Vec<u8> {
    let strings = b"TownmainMaintown";
    let places_off = 64u32 + strings.len() as u32;
    let aliases_off = places_off + 32;
    let streets_off = aliases_off + 16;
    let houses_off = streets_off + 36;
    let houses = [1u8, 1, b'1', 0, 0, 0, 0];
    let mut places = Vec::new();
    places.extend_from_slice(&0u32.to_le_bytes());
    places.extend_from_slice(&4u16.to_le_bytes());
    places.push(8);
    places.push(0);
    places.extend_from_slice(&10u32.to_le_bytes());
    places.extend_from_slice(&1u32.to_le_bytes());
    places.extend_from_slice(&52_520_000i32.to_le_bytes());
    places.extend_from_slice(&13_400_000i32.to_le_bytes());
    places.extend_from_slice(&0u32.to_le_bytes());
    places.extend_from_slice(&1u32.to_le_bytes());
    let mut aliases = Vec::new();
    aliases.extend_from_slice(&12u32.to_le_bytes());
    aliases.extend_from_slice(&4u16.to_le_bytes());
    aliases.extend_from_slice(&4u16.to_le_bytes());
    aliases.extend_from_slice(&0u32.to_le_bytes());
    aliases.extend_from_slice(&0u32.to_le_bytes());
    let mut streets = Vec::new();
    streets.extend_from_slice(&4u32.to_le_bytes());
    streets.extend_from_slice(&4u16.to_le_bytes());
    streets.extend_from_slice(&4u16.to_le_bytes());
    streets.extend_from_slice(&8u32.to_le_bytes());
    streets.extend_from_slice(&12u32.to_le_bytes());
    streets.push(0);
    streets.push(0);
    streets.extend_from_slice(&0u16.to_le_bytes());
    streets.extend_from_slice(&52_520_000i32.to_le_bytes());
    streets.extend_from_slice(&13_400_000i32.to_le_bytes());
    streets.extend_from_slice(&0u32.to_le_bytes());
    streets.extend_from_slice(&7u32.to_le_bytes());
    let mut payload = Vec::new();
    payload.extend_from_slice(strings);
    payload.extend_from_slice(&places);
    payload.extend_from_slice(&aliases);
    payload.extend_from_slice(&streets);
    payload.extend_from_slice(&houses);
    let crc = crc32_ieee(&payload);
    let mut out = Vec::new();
    out.extend_from_slice(b"SMGC");
    for field in [
        1,
        0,
        crc,
        1,
        1,
        1,
        1,
        64,
        strings.len() as u32,
        places_off,
        aliases_off,
        streets_off,
        houses_off,
        houses.len() as u32,
        0,
    ] {
        out.extend_from_slice(&field.to_le_bytes());
    }
    assert_eq!(out.len(), 64);
    out.extend_from_slice(&payload);
    out
}

fn write_temp(name: &str, builder: &ImageBuilder) -> (PathBuf, ImageSummary) {
    let path = temp_path(name);
    let summary = write_scootiemap(&path, builder).unwrap();
    (path, summary)
}

#[test]
fn roundtrip_determinism_header_ranges_and_index_files() {
    let builder = sample_builder();
    let (path1, summary1) = write_temp("roundtrip-a", &builder);
    let (path2, summary2) = write_temp("roundtrip-b", &builder);
    let bytes1 = fs::read(&path1).unwrap();
    let bytes2 = fs::read(&path2).unwrap();
    assert_eq!(bytes1, bytes2, "identical inputs must be byte-identical");
    assert_eq!(summary1, summary2);
    assert_eq!(summary1.file_len as usize, bytes1.len());
    assert_eq!(summary1.file_sha256, sha256(&bytes1));

    let decoded = read_scootiemap(&path1).unwrap();
    assert_eq!(decoded.region, builder.region);
    assert_eq!(decoded.version, builder.version);
    assert_eq!(decoded.geocoder_bin, builder.geocoder_bin);
    assert_eq!(decoded.geocoder_pack, None);
    assert_eq!(decoded.metadata, builder.metadata);
    assert_eq!(decoded.summary, summary1);
    assert_eq!(verify_scootiemap(&path1).unwrap(), summary1);

    let mut want_tiles = builder.tiles.clone();
    want_tiles.sort_by_key(|tile| tile.key);
    assert_eq!(decoded.tiles, want_tiles);
    let mut want_router = builder.router_chunks.clone();
    want_router.sort_by_key(|chunk| chunk.id);
    assert_eq!(decoded.router_chunks, want_router);

    let header = read_header_from_file(&path1).unwrap();
    assert_eq!(header.region, builder.region);
    assert_eq!(header.version, builder.version);
    assert_eq!(header.file_len, summary1.file_len);
    assert_eq!(header.header_len, summary1.header_len);
    assert!(header.header_len >= 9_000 && header.header_len <= 12_000);
    assert_eq!(header.tiles_count, builder.tiles.len() as u64);
    assert_eq!(
        header.router_chunks_count,
        builder.router_chunks.len() as u64
    );
    assert!(header.geocoder_chunks_count >= 2);
    assert_eq!(header.metadata_sha256, sha256(&builder.metadata));
    assert_eq!(header.tiles_range().0, header.header_len);
    assert_eq!(
        header.router_range().0,
        header.tiles_range().0 + header.tiles_range().1
    );
    assert_eq!(
        header.geocoder_range().0,
        header.router_range().0 + header.router_range().1
    );
    assert_eq!(
        header.metadata_range().0,
        header.geocoder_range().0 + header.geocoder_range().1
    );
    assert_eq!(
        header.index_range().0,
        header.metadata_range().0 + header.metadata_range().1
    );
    assert_eq!(
        header.index_range().0 + header.index_range().1,
        header.file_len
    );

    // Header can be parsed from an exact prefix, with trailing bytes, or fails truncated.
    let header_bytes = &bytes1[..header.header_len as usize];
    assert_eq!(read_header_from_bytes(header_bytes).unwrap(), header);
    assert_eq!(read_header_from_bytes(&bytes1).unwrap(), header);
    assert!(read_header_from_bytes(&header_bytes[..header_bytes.len() - 1]).is_err());
    assert!(read_header_from_bytes(&header_bytes[..32]).is_err());

    // Range-fetch individual bucket tables from bytes and path; entries match payloads.
    let mut nonempty_tables = 0usize;
    let mut total_index_bytes = 0usize;
    let mut max_table_compressed = 0usize;
    let mut max_table_raw = 0usize;
    for component in ComponentKind::ALL {
        for bucket in 0..BUCKET_COUNT {
            let desc = header.bucket_descriptor(component, bucket).unwrap();
            let compressed = if desc.compressed_len == 0 {
                assert_eq!(desc.offset, 0);
                Vec::new()
            } else {
                nonempty_tables += 1;
                total_index_bytes += desc.compressed_len as usize;
                max_table_compressed = max_table_compressed.max(desc.compressed_len as usize);
                max_table_raw = max_table_raw.max(desc.raw_len as usize);
                let start = desc.offset as usize;
                let end = start + desc.compressed_len as usize;
                assert!(start >= header.index_offset as usize);
                assert!(end <= (header.index_offset + header.index_len) as usize);
                bytes1[start..end].to_vec()
            };
            let from_bytes =
                read_bucket_table_from_bytes(&compressed, &header, component, bucket).unwrap();
            let from_file =
                read_bucket_table_from_file(&path1, &header, component, bucket).unwrap();
            assert_eq!(from_bytes, from_file);
            assert_eq!(from_bytes.component, component);
            assert_eq!(from_bytes.bucket, bucket);
            assert_eq!(from_bytes.root, desc.root);
            assert_eq!(header.bucket_root(component, bucket).unwrap(), desc.root);
            for entry in &from_bytes.entries {
                let start = entry.data_offset() as usize;
                let end = start + entry.data_len() as usize;
                assert!(start >= header.component_data_range(component).0 as usize);
                assert!(
                    end <= header.component_data_range(component).0 as usize
                        + header.component_data_range(component).1 as usize
                );
                assert_eq!(sha256(&bytes1[start..end]), entry.sha256());
                if let IndexEntry::Chunk { raw_len, .. } = entry {
                    let chunk = entry.to_chunk(bytes1[start..end].to_vec()).unwrap();
                    assert_eq!(
                        decode_component_chunk_raw(&chunk).unwrap().len(),
                        *raw_len as usize
                    );
                    assert!(entry.to_chunk(Vec::new()).is_err());
                }
            }
        }
    }
    assert!(nonempty_tables > 0);
    assert_eq!(total_index_bytes as u64, header.index_len);
    // Legacy/variant zstd-stored bucket tables remain decodable when stored_len != raw_len.
    let mut dense = sample_builder();
    dense.tiles = (0..640u32)
        .map(|i| {
            TileBlob::new(
                TileKey::new(8, i % 32, i / 32),
                format!("dense tile payload {i}").into_bytes(),
            )
        })
        .collect();
    let (dense_path, _) = write_temp("zstd-table-dense", &dense);
    let dense_bytes = fs::read(&dense_path).unwrap();
    let dense_header = read_header_from_file(&dense_path).unwrap();
    let mut zstd_table: Option<(ComponentKind, usize, u64, u32, [u8; 32])> = None;
    for component in ComponentKind::ALL {
        for bucket in 0..BUCKET_COUNT {
            let desc = dense_header.bucket_descriptor(component, bucket).unwrap();
            let candidate = match zstd_table {
                None => Some((component, bucket, desc.offset, desc.raw_len, desc.root)),
                Some(best) if desc.raw_len > best.3 => {
                    Some((component, bucket, desc.offset, desc.raw_len, desc.root))
                }
                other => other,
            };
            zstd_table = candidate;
        }
    }
    let (z_component, z_bucket, z_offset, z_raw_len, z_root) = zstd_table.unwrap();
    assert!(z_raw_len >= 200);
    let raw_table = &dense_bytes[z_offset as usize..z_offset as usize + z_raw_len as usize];
    let compressed_table = compress_raw(raw_table);
    assert_ne!(compressed_table.len(), raw_table.len());
    let mut z_header = dense_header.clone();
    z_header.buckets[z_component.index()][z_bucket].compressed_len = compressed_table.len() as u32;
    z_header.buckets[z_component.index()][z_bucket].raw_len = raw_table.len() as u32;
    z_header.buckets[z_component.index()][z_bucket].root = z_root;
    let table =
        read_bucket_table_from_bytes(&compressed_table, &z_header, z_component, z_bucket).unwrap();
    let expected =
        read_bucket_table_from_file(&dense_path, &dense_header, z_component, z_bucket).unwrap();
    assert_eq!(table, expected);
    let _ = fs::remove_file(&dense_path);
    eprintln!(
        "synthetic: file_len={} header_len={} index_len={} nonempty_buckets={} max_bucket_compressed={} max_bucket_raw={}",
        summary1.file_len,
        summary1.header_len,
        summary1.index_len,
        nonempty_tables,
        max_table_compressed,
        max_table_raw
    );

    // Installed index roundtrip.
    let index = read_index_from_file(&path1).unwrap();
    let installed = load_installed_index_from_scootiemap(&path1).unwrap();
    assert_eq!(index, installed);
    assert_eq!(index.header, header);
    for component in ComponentKind::ALL {
        for bucket in 0..BUCKET_COUNT {
            assert_eq!(
                index.bucket(component, bucket).root,
                index.bucket_root(component, bucket)
            );
        }
    }
    let index_path = temp_path("roundtrip-index");
    write_index_file(&index_path, &index).unwrap();
    let index_file_bytes = fs::read(&index_path).unwrap();
    assert!(!index_file_bytes.is_empty());
    let read_back = read_index_file(&index_path).unwrap();
    assert_eq!(read_back, index);
    assert!(compare_bucket_roots(&read_back, &header).is_empty());
    eprintln!(
        "synthetic: installed_index_file_bytes={}",
        index_file_bytes.len()
    );

    for path in [path1, path2, index_path] {
        let _ = fs::remove_file(path);
    }
}

#[test]
fn compare_bucket_roots_locates_changed_content() {
    let builder = sample_builder();
    let (local_path, _) = write_temp("compare-local", &builder);
    let local_index = read_index_from_file(&local_path).unwrap();
    let local_header = read_header_from_file(&local_path).unwrap();

    let mut changed = builder.clone();
    let changed_key = TileKey::new(8, 2, 3);
    for tile in &mut changed.tiles {
        if tile.key == changed_key {
            tile.bytes = b"tile changed content".to_vec();
        }
    }
    changed.router_chunks[0].bytes = compress_raw(b"router changed payload");
    changed.router_chunks[0].sha256 = sha256(&changed.router_chunks[0].bytes);
    changed.router_chunks[0].raw_len = b"router changed payload".len() as u32;
    changed.geocoder_bin = build_smgc(
        b"Berlin changed\0Scootieweg\0",
        &[0xABu8; 64],
        &[0xCDu8; 32],
        &[0xEFu8; 72],
        &[1, 2, 3, 4, 5],
    );
    changed.metadata = b"metadata changed".to_vec();

    let (target_path, target_summary) = write_temp("compare-target", &changed);
    let target_header = read_header_from_file(&target_path).unwrap();
    assert_ne!(target_summary.root, local_header.index_root);

    let diff = compare_bucket_roots(&local_index, &target_header);
    assert!(!diff.is_empty());
    assert!(
        diff.len() < 12,
        "edit should change only a few buckets: {diff:?}"
    );

    let changed_tile_bucket = local_index.buckets[ComponentKind::Tiles.index()]
        .iter()
        .find(|table| {
            table
                .entries
                .iter()
                .any(|entry| matches!(entry, IndexEntry::Tile { key, .. } if *key == changed_key))
        })
        .unwrap()
        .bucket;
    assert!(diff.contains(&(ComponentKind::Tiles, changed_tile_bucket)));

    let changed_router_id = changed.router_chunks[0].id;
    let changed_router_bucket = local_index.buckets[ComponentKind::Router.index()]
        .iter()
        .find(|table| {
            table.entries.iter().any(
                |entry| matches!(entry, IndexEntry::Chunk { id, .. } if *id == changed_router_id),
            )
        })
        .unwrap()
        .bucket;
    assert!(diff.contains(&(ComponentKind::Router, changed_router_bucket)));
    assert!(diff
        .iter()
        .any(|(component, _)| *component == ComponentKind::Geocoder));

    let unchanged_key = TileKey::new(6, 1, 1);
    let unchanged_bucket = local_index.buckets[ComponentKind::Tiles.index()]
        .iter()
        .find(|table| {
            table
                .entries
                .iter()
                .any(|entry| matches!(entry, IndexEntry::Tile { key, .. } if *key == unchanged_key))
        })
        .unwrap()
        .bucket;
    if unchanged_bucket != changed_tile_bucket {
        assert!(!diff.contains(&(ComponentKind::Tiles, unchanged_bucket)));
    }

    // Metadata-only change alters the image root but no bucket roots.
    let mut metadata_only = builder.clone();
    metadata_only.metadata = b"only metadata changed".to_vec();
    let (meta_path, meta_summary) = write_temp("compare-meta", &metadata_only);
    let meta_header = read_header_from_file(&meta_path).unwrap();
    assert_ne!(meta_summary.root, local_header.index_root);
    assert!(compare_bucket_roots(&local_index, &meta_header).is_empty());

    for path in [local_path, target_path, meta_path] {
        let _ = fs::remove_file(path);
    }
}

fn patterned_bytes(len: usize, seed: u32) -> Vec<u8> {
    let mut x = seed;
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        x = x.wrapping_mul(1664525).wrapping_add(1013904223);
        // Mix in repeated structure so zstd sees compressible data.
        out.push(((x >> 16) as u8).wrapping_add((i % 251) as u8));
    }
    out
}

#[test]
fn geocoder_cdc_localizes_edits_and_reuses_sections() {
    let strings = patterned_bytes(300_000, 7);
    let places = patterned_bytes(64 * 32, 11);
    let aliases = patterned_bytes(32 * 16, 13);
    let streets = patterned_bytes(64 * 36, 17);
    let houses = patterned_bytes(40_000, 19);
    let original = build_smgc(&strings, &places, &aliases, &streets, &houses);

    let chunks = geocoder_chunks_from_bytes(&original).unwrap();
    assert_eq!(chunks, encode_geocoder_chunks(&original).unwrap());
    assert_eq!(decode_geocoder_chunks(&chunks).unwrap(), original);
    let strings_chunks = chunks
        .iter()
        .filter(|chunk| chunk.section == GEOCODER_SECTION_STRINGS)
        .count();
    assert!(
        strings_chunks >= 10,
        "expected CDC split, got {strings_chunks}"
    );
    for chunk in &chunks {
        assert_eq!(chunk.codec, CODEC_ZSTD);
        assert_eq!(sha256(&chunk.bytes), chunk.sha256);
        assert_eq!(
            decode_component_chunk_raw(chunk).unwrap().len(),
            chunk.raw_len as usize
        );
    }

    // Edit a small span in the middle of strings.
    let mut strings2 = strings.clone();
    let edit_at = strings.len() / 2;
    for i in 0..64 {
        strings2[edit_at + i] ^= 0x3C;
    }
    let edited = build_smgc(&strings2, &places, &aliases, &streets, &houses);
    let chunks2 = encode_geocoder_chunks(&edited).unwrap();
    assert_eq!(decode_geocoder_chunks(&chunks2).unwrap(), edited);

    let ids1: HashSet<u64> = chunks.iter().map(|chunk| chunk.id).collect();
    let ids2: HashSet<u64> = chunks2.iter().map(|chunk| chunk.id).collect();
    let shared = ids1.intersection(&ids2).count();
    assert!(
        shared >= chunks.len() - 4,
        "strings edit changed too many chunks: shared {shared}/{}",
        chunks.len()
    );
    for chunk in chunks2.iter().filter(|chunk| {
        chunk.section != GEOCODER_SECTION_STRINGS && chunk.section != GEOCODER_SECTION_HEADER
    }) {
        assert!(
            ids1.contains(&chunk.id),
            "unchanged section {} chunk changed",
            chunk.section
        );
    }

    // Edit houses only: all other sections reuse unchanged chunks.
    let mut houses2 = houses.clone();
    houses2[10_000] ^= 0xFF;
    let houses_edited = build_smgc(&strings, &places, &aliases, &streets, &houses2);
    let chunks3 = encode_geocoder_chunks(&houses_edited).unwrap();
    assert_eq!(decode_geocoder_chunks(&chunks3).unwrap(), houses_edited);
    for chunk in chunks3.iter().filter(|chunk| {
        chunk.section != GEOCODER_SECTION_HOUSES && chunk.section != GEOCODER_SECTION_HEADER
    }) {
        assert!(ids1.contains(&chunk.id), "other section chunk changed");
    }
    assert_ne!(
        chunks3
            .iter()
            .filter(|chunk| chunk.section == GEOCODER_SECTION_HOUSES)
            .map(|chunk| chunk.id)
            .collect::<Vec<_>>(),
        chunks
            .iter()
            .filter(|chunk| chunk.section == GEOCODER_SECTION_HOUSES)
            .map(|chunk| chunk.id)
            .collect::<Vec<_>>()
    );
}

#[test]
fn corrupt_and_truncated_inputs_are_rejected() {
    let builder = sample_builder();
    let (path, _summary) = write_temp("corrupt-base", &builder);
    let bytes = fs::read(&path).unwrap();
    let header = read_header_from_file(&path).unwrap();

    let write_bad = |name: &str, data: &[u8]| -> PathBuf {
        let p = temp_path(name);
        fs::write(&p, data).unwrap();
        p
    };

    // Header magic/version/flags/roots.
    let mut bad = bytes.clone();
    bad[0] ^= 0x01;
    assert!(read_header_from_bytes(&bad).is_err());
    let p = write_bad("bad-magic", &bad);
    assert!(read_header_from_file(&p).is_err());
    assert!(verify_scootiemap(&p).is_err());

    let mut bad = bytes.clone();
    bad[8] = 99;
    assert!(read_header_from_bytes(&bad).is_err());
    let mut bad = bytes.clone();
    bad[12] = 1;
    assert!(read_header_from_bytes(&bad).is_err());

    let mut bad = bytes.clone();
    bad[112] ^= 0x01; // index_root
    assert!(read_header_from_bytes(&bad).is_err());
    let mut bad = bytes.clone();
    bad[144] ^= 0x01; // tile_root
    assert!(read_header_from_bytes(&bad).is_err());

    // Header section overlap: point tiles data into header without touching roots.
    let mut bad = bytes.clone();
    let length = bad.len();
    bad[32..40].copy_from_slice(&0u64.to_le_bytes());
    let p = write_bad("overlap-sections", &bad);
    assert!(read_header_from_bytes(&bytes[..length]).is_ok());
    assert!(read_header_from_bytes(&bad).is_err());
    let _ = fs::remove_file(p);

    // Header_len inconsistent.
    let mut bad = bytes.clone();
    bad[24..32].copy_from_slice(&(header.header_len + 8).to_le_bytes());
    assert!(read_header_from_bytes(&bad).is_err());

    // Region length absurd / oversized counts.
    let mut bad = bytes.clone();
    bad[336..340].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(read_header_from_bytes(&bad).is_err());
    let mut bad = bytes.clone();
    let huge_count = u64::MAX / 2;
    bad[312..320].copy_from_slice(&huge_count.to_le_bytes());
    // Header parse accepts counts out of root, but index/full read reject them.
    assert!(read_header_from_bytes(&bad).is_ok());
    let p = write_bad("huge-count", &bad);
    assert!(read_index_from_file(&p).is_err());
    assert!(verify_scootiemap(&p).is_err());

    // Truncated and extended files.
    let p = write_bad("truncated", &bytes[..bytes.len() - 1]);
    assert!(read_header_from_file(&p).is_err());
    assert!(read_scootiemap(&p).is_err());
    let mut extended = bytes.clone();
    extended.push(0);
    let p = write_bad("extended", &extended);
    assert!(read_header_from_file(&p).is_err());
    assert!(read_scootiemap(&p).is_err());

    // Corrupt metadata payload.
    let mut bad = bytes.clone();
    bad[header.metadata_offset as usize] ^= 0x01;
    let p = write_bad("bad-metadata", &bad);
    assert!(verify_scootiemap(&p).is_err());

    // Corrupt tile payload.
    let mut bad = bytes.clone();
    bad[header.tiles_data_offset as usize + 2] ^= 0x01;
    let p = write_bad("bad-tile", &bad);
    assert!(verify_scootiemap(&p).is_err());

    // Corrupt router chunk payload.
    if header.router_data_len > 0 {
        let mut bad = bytes.clone();
        bad[header.router_data_offset as usize + 1] ^= 0x01;
        let p = write_bad("bad-router", &bad);
        assert!(verify_scootiemap(&p).is_err());
    }

    // Corrupt geocoder chunk payload.
    if header.geocoder_data_len > 0 {
        let mut bad = bytes.clone();
        bad[header.geocoder_data_offset as usize + 1] ^= 0x01;
        let p = write_bad("bad-geocoder", &bad);
        assert!(verify_scootiemap(&p).is_err());
    }

    // Corrupt a bucket table compressed payload.
    let mut corrupted_table = false;
    for component in ComponentKind::ALL {
        for bucket in 0..BUCKET_COUNT {
            let desc = header.bucket_descriptor(component, bucket).unwrap();
            if desc.compressed_len > 0 {
                let mut bad = bytes.clone();
                bad[desc.offset as usize] ^= 0xFF;
                let p = write_bad("bad-bucket-table", &bad);
                assert!(read_index_from_file(&p).is_err());
                assert!(verify_scootiemap(&p).is_err());
                corrupted_table = true;
                break;
            }
        }
        if corrupted_table {
            break;
        }
    }
    assert!(corrupted_table);

    // Oversized entry count inside a compressed bucket table with bounded allocation.
    let mut fake_header = header.clone();
    let mut raw_table = Vec::new();
    raw_table.extend_from_slice(b"SMBT");
    raw_table.push(1);
    raw_table.push(0);
    raw_table.push(0);
    raw_table.push(0);
    raw_table.extend_from_slice(&[0u8; 32]);
    raw_table.extend_from_slice(&u32::MAX.to_le_bytes());
    let compressed = compress_raw(&raw_table);
    fake_header.buckets[ComponentKind::Tiles.index()][0] = BucketDescriptor {
        offset: 0,
        compressed_len: compressed.len() as u32,
        raw_len: raw_table.len() as u32,
        root: [0u8; 32],
    };
    assert!(
        read_bucket_table_from_bytes(&compressed, &fake_header, ComponentKind::Tiles, 0).is_err()
    );

    // Corrupt installed index files.
    let index = read_index_from_file(&path).unwrap();
    let index_path = temp_path("corrupt-index-base");
    write_index_file(&index_path, &index).unwrap();
    let index_bytes = fs::read(&index_path).unwrap();
    let mut bad = index_bytes.clone();
    bad[0] ^= 1;
    let p = write_bad("bad-index-magic", &bad);
    assert!(read_index_file(&p).is_err());
    let p = write_bad("truncated-index", &index_bytes[..index_bytes.len() - 4]);
    assert!(read_index_file(&p).is_err());

    let _ = fs::remove_file(path);
    let _ = fs::remove_file(index_path);
}

#[test]
fn invalid_smgc_geocoder_inputs_are_rejected() {
    let valid = sample_smgc();
    assert!(encode_geocoder_chunks(&valid).is_ok());
    assert_eq!(encode_geocoder_chunks(&[]).unwrap(), Vec::new());
    assert_eq!(decode_geocoder_chunks(&[]).unwrap(), Vec::<u8>::new());

    assert!(encode_geocoder_chunks(&valid[..32]).is_err());
    let mut bad = valid.clone();
    bad[0] = b'X';
    assert!(encode_geocoder_chunks(&bad).is_err());
    let mut bad = valid.clone();
    bad[4..8].copy_from_slice(&2u32.to_le_bytes());
    assert!(encode_geocoder_chunks(&bad).is_err());
    let mut bad = valid.clone();
    let last = bad.len() - 1;
    bad[last] ^= 0xFF;
    assert!(encode_geocoder_chunks(&bad).is_err());

    // Non-contiguous section offsets (places_off shifted) with payload CRC intact.
    let mut bad = valid.clone();
    let places_off = u32::from_le_bytes(bad[40..44].try_into().unwrap());
    bad[40..44].copy_from_slice(&(places_off + 4).to_le_bytes());
    assert!(encode_geocoder_chunks(&bad).is_err());
    // Houses length beyond EOF.
    let mut bad = valid.clone();
    let houses_len = u32::from_le_bytes(bad[56..60].try_into().unwrap());
    bad[56..60].copy_from_slice(&(houses_len + 1).to_le_bytes());
    assert!(encode_geocoder_chunks(&bad).is_err());
}

#[test]
fn router_chunk_section_ordinal_and_from_pack3_are_preserved() {
    use scootie_router_format::pack3::Pack3Chunk;

    let pack3_chunk = |id: u64, raw: &[u8], section: u8, ordinal: u32| {
        let bytes = compress_raw(raw);
        let sha256 = sha256(&bytes);
        let p3 = Pack3Chunk {
            id,
            bytes,
            raw_len: raw.len() as u32,
            sha256,
            section,
            ordinal,
        };
        let converted = ComponentChunk::from_pack3(&p3);
        assert_eq!(converted.id, id);
        assert_eq!(converted.bytes, p3.bytes);
        assert_eq!(converted.raw_len, p3.raw_len);
        assert_eq!(converted.sha256, p3.sha256);
        assert_eq!(converted.codec, CODEC_ZSTD);
        assert_eq!(converted.section, section);
        assert_eq!(converted.ordinal, ordinal);
        converted
    };

    let c1 = pack3_chunk(100, b"name section chunk payload", 2, 7);
    let c2 = pack3_chunk(101, b"edge section chunk payload", 6, 133);
    let mut builder = sample_builder();
    builder.router_chunks = vec![c2.clone(), c1.clone()];

    let (path, summary) = write_temp("router-section-ordinal", &builder);
    let decoded = read_scootiemap(&path).unwrap();
    assert_eq!(decoded.summary, summary);
    assert_eq!(decoded.router_chunks, vec![c1.clone(), c2.clone()]);
    assert_eq!(decoded.router_chunks[0].section, 2);
    assert_eq!(decoded.router_chunks[0].ordinal, 7);
    assert_eq!(decoded.router_chunks[1].section, 6);
    assert_eq!(decoded.router_chunks[1].ordinal, 133);

    let header = read_header_from_file(&path).unwrap();
    let index = read_index_from_file(&path).unwrap();
    let mut found = Vec::new();
    for table in &index.buckets[ComponentKind::Router.index()] {
        for entry in &table.entries {
            match entry {
                IndexEntry::Chunk {
                    id,
                    section,
                    ordinal,
                    ..
                } => found.push((*id, *section, *ordinal)),
                IndexEntry::Tile { .. } => panic!("tile entry in router bucket"),
            }
        }
        let from_file =
            read_bucket_table_from_file(&path, &header, ComponentKind::Router, table.bucket)
                .unwrap();
        assert_eq!(&from_file, table);
    }
    found.sort_unstable();
    assert_eq!(found, vec![(100, 2, 7), (101, 6, 133)]);
    let _ = fs::remove_file(path);

    // Router section must be a pack3 record-kind section (1..=6).
    let mut bad = sample_builder();
    bad.router_chunks[0].section = 0;
    assert!(write_scootiemap(&temp_path("router-section-zero"), &bad).is_err());
    let mut bad = sample_builder();
    bad.router_chunks[0].section = 7;
    assert!(write_scootiemap(&temp_path("router-section-seven"), &bad).is_err());
}

#[test]
fn raw_geocoder_pack_roundtrip_and_validation() {
    use scootie_router_format::geocoder_pack::{materialize_smgc_v1, package_geocoder};

    let smgc = packable_smgc();
    let pack = package_geocoder(&smgc).unwrap();
    let canonical = materialize_smgc_v1(&pack).unwrap();
    let mut builder = sample_builder();
    builder.geocoder_bin = smgc.clone();
    builder.geocoder_pack = Some(pack.clone());

    let (path1, summary1) = write_temp("pack-a", &builder);
    let (path2, summary2) = write_temp("pack-b", &builder);
    assert_eq!(fs::read(&path1).unwrap(), fs::read(&path2).unwrap());
    assert_eq!(summary1, summary2);

    let header = read_header_from_file(&path1).unwrap();
    assert_eq!(header.geocoder_chunks_count, 1);
    assert_eq!(header.geocoder_bin_len, canonical.len() as u64);
    assert_eq!(header.geocoder_bin_sha256, sha256(&canonical));

    let index = read_index_from_file(&path1).unwrap();
    let geocoder_entries: Vec<_> = index.buckets[ComponentKind::Geocoder.index()]
        .iter()
        .flat_map(|table| table.entries.iter())
        .collect();
    assert_eq!(geocoder_entries.len(), 1);
    let IndexEntry::Chunk {
        id,
        section,
        ordinal,
        data_len,
        raw_len,
        codec,
        sha256: stored_sha,
        ..
    } = geocoder_entries[0]
    else {
        panic!("expected geocoder chunk entry");
    };
    assert!(*id != 0);
    assert_eq!(*section, GEOCODER_PACK_SECTION);
    assert_eq!(*ordinal, 0);
    assert_eq!(*data_len, pack.len() as u64);
    assert_eq!(*raw_len, pack.len() as u32);
    assert_eq!(*codec, CODEC_RAW);
    assert_eq!(*stored_sha, sha256(&pack));
    assert_eq!(
        compute_chunk_component_root(
            ComponentKind::Geocoder,
            &[ComponentChunk {
                id: *id,
                bytes: pack.clone(),
                raw_len: pack.len() as u32,
                sha256: *stored_sha,
                codec: CODEC_RAW,
                section: *section,
                ordinal: *ordinal,
            }],
        )
        .unwrap(),
        header.geocoder_root
    );

    let decoded = read_scootiemap(&path1).unwrap();
    assert_eq!(decoded.geocoder_pack.as_deref(), Some(pack.as_slice()));
    assert_eq!(decoded.geocoder_bin, canonical);
    assert_eq!(decoded.summary, summary1);
    assert_eq!(verify_scootiemap(&path1).unwrap(), summary1);

    let index_path = temp_path("pack-index");
    write_index_file(&index_path, &index).unwrap();
    assert_eq!(read_index_file(&index_path).unwrap(), index);

    // Header canonical SMGC hash/length must match materialization.
    let mut bytes = fs::read(&path1).unwrap();
    bytes[280] ^= 1;
    let bad_hash = temp_path("pack-bad-hash");
    fs::write(&bad_hash, &bytes).unwrap();
    assert!(read_scootiemap(&bad_hash).is_err());

    // Corrupt pack payload is rejected on write and read.
    let mut bad_pack = pack.clone();
    bad_pack[100] ^= 1;
    let mut bad_builder = builder.clone();
    bad_builder.geocoder_pack = Some(bad_pack);
    let p = temp_path("pack-bad-input");
    assert!(write_scootiemap(&p, &bad_builder).is_err());

    let _ = fs::remove_file(path1);
    let _ = fs::remove_file(path2);
    let _ = fs::remove_file(bad_hash);
    let _ = fs::remove_file(p);
    let _ = fs::remove_file(index_path);
}

#[test]
fn empty_components_roundtrip() {
    let builder = ImageBuilder {
        region: "empty-region".to_string(),
        version: "v0".to_string(),
        tiles: Vec::new(),
        router_chunks: Vec::new(),
        geocoder_bin: Vec::new(),
        geocoder_pack: None,
        metadata: Vec::new(),
    };
    let (path, summary) = write_temp("empty-components", &builder);
    let header = read_header_from_file(&path).unwrap();
    assert_eq!(header.index_len, 0);
    assert_eq!(header.tiles_data_len, 0);
    assert_eq!(header.router_data_len, 0);
    assert_eq!(header.geocoder_data_len, 0);
    let decoded = read_scootiemap(&path).unwrap();
    assert!(decoded.tiles.is_empty());
    assert!(decoded.router_chunks.is_empty());
    assert!(decoded.geocoder_bin.is_empty());
    assert!(decoded.metadata.is_empty());
    assert_eq!(decoded.summary, summary);
    let index = read_index_from_file(&path).unwrap();
    let index_path = temp_path("empty-index");
    write_index_file(&index_path, &index).unwrap();
    assert_eq!(read_index_file(&index_path).unwrap(), index);
    let _ = fs::remove_file(path);
    let _ = fs::remove_file(index_path);
}

#[test]
fn invalid_builder_inputs_are_rejected() {
    let mut builder = sample_builder();
    builder
        .tiles
        .push(TileBlob::new(TileKey::new(8, 2, 3), b"duplicate".to_vec()));
    let path = temp_path("dup-tile");
    assert!(write_scootiemap(&path, &builder).is_err());

    let mut builder = sample_builder();
    builder.router_chunks.push(builder.router_chunks[0].clone());
    let path = temp_path("dup-router");
    assert!(write_scootiemap(&path, &builder).is_err());

    let mut builder = sample_builder();
    builder.router_chunks[0].sha256[0] ^= 1;
    let path = temp_path("bad-router-hash");
    assert!(write_scootiemap(&path, &builder).is_err());

    let mut builder = sample_builder();
    builder.geocoder_bin[0] = b'X';
    let path = temp_path("bad-geocoder-input");
    assert!(write_scootiemap(&path, &builder).is_err());
}
