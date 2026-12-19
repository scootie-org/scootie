use scootie_router_format::patch::*;
use scootie_router_format::row::*;
use scootie_router_format::*;

fn sample_records() -> Vec<RawRecord> {
    let name = NameRecord {
        text: "Hauptstraße".to_string(),
    };
    let name_key = content_key(b"name", name.text.as_bytes());
    let ref_name = NameRecord {
        text: "B 1".to_string(),
    };
    let ref_key = content_key(b"ref", ref_name.text.as_bytes());
    let geom = GeometryRecord {
        points: vec![
            Point::new(525_000_000, 97_000_000),
            Point::new(525_001_000, 97_001_000),
            Point::new(525_003_500, 97_004_000),
        ],
    };
    let geom_key = content_key(b"geom", &geom.encode());
    let a = NodeRecord {
        key: 1001,
        lat_e7: 525_000_000,
        lon_e7: 97_000_000,
        density: 3,
        flags: node_flags::DRIVE_ON_RIGHT,
        incoming: vec![11],
        outgoing: vec![10],
        turn_matrix: vec![0x00, 0x05],
    };
    let b = NodeRecord {
        key: 1002,
        lat_e7: 525_003_500,
        lon_e7: 97_004_000,
        density: 1,
        flags: node_flags::STOP_SIGN,
        incoming: vec![10],
        outgoing: vec![11],
        turn_matrix: vec![0x00, 0x02],
    };
    let edge = EdgeRecord {
        key: 10,
        from: 1001,
        to: 1002,
        way_id: 100,
        llindex: 37,
        name_key,
        ref_key: NONE_KEY,
        names: Vec::new(),
        lane_count: 0,
        name_consistency: 0,
        geom_key,
        speed_kph: 30,
        speed_limit_kph: 30,
        length_m: 100,
        grade_index: FLAT_GRADE_INDEX,
        road_class: road_class::RESIDENTIAL,
        use_type: use_type::ROAD,
        surface: surface::PAVED,
        density: 3,
        flags: edge_flags::ROUNDABOUT,
        access_forward: 2031,
        access_reverse: 258,
        geom_reversed: false,
    };
    let reverse = EdgeRecord {
        key: 11,
        from: 1002,
        to: 1001,
        way_id: 100,
        llindex: 37,
        name_key,
        ref_key: NONE_KEY,
        names: Vec::new(),
        lane_count: 0,
        name_consistency: 0,
        geom_key,
        speed_kph: 30,
        speed_limit_kph: 30,
        length_m: 100,
        grade_index: FLAT_GRADE_INDEX,
        road_class: road_class::RESIDENTIAL,
        use_type: use_type::ROAD,
        surface: surface::PAVED,
        density: 3,
        flags: 0,
        access_forward: 258,
        access_reverse: 2031,
        geom_reversed: true,
    };
    let mut edge_key = content_key(b"edge", &[1, 2, 3]);
    if derive_check_edge(edge.way_id, edge.from, edge.to, edge.geom_reversed) == edge_key {
        edge_key ^= 1;
    }
    let via = ViaRestrictionRecord {
        key: 5000,
        kind: via_restriction_kind::NO,
        from_edges: vec![10],
        via_edges: vec![11],
        to_edges: vec![12],
    };
    let spatial = SpatialRecord {
        key: spatial_key(52, 9),
        edges: vec![10, 11],
    };
    vec![
        edge.raw(),
        reverse.raw(),
        RawRecord::new(RecordKind::Edge, edge_key, edge.encode()),
        b.raw(),
        a.raw(),
        geom.raw(geom_key),
        name.raw(name_key),
        ref_name.raw(ref_key),
        spatial.raw(),
        via.raw(),
    ]
}

fn derive_check_edge(way_id: u64, from: u64, to: u64, reversed: bool) -> u64 {
    // pack3-compatible edge key derivation used by mapgen for ordinal 0.
    let mut hasher = sha2::Sha256::new();
    use sha2::Digest;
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

#[test]
fn row_roundtrip_and_derived_keys() {
    let records = sample_records();
    for record in &records {
        let row = encode_row(record).unwrap();
        assert_eq!(encode_row(record).unwrap(), row, "deterministic row encode");
        let decoded = decode_row(&row).unwrap();
        assert_eq!(&decoded, record, "row roundtrip kind={}", record.kind as u8);
    }
    // Raw fallback preserves non-canonical payload bytes verbatim.
    let mut edge = EdgeRecord::decode(
        7,
        &sample_records()
            .into_iter()
            .find(|r| r.kind == RecordKind::Edge && r.key == 10)
            .unwrap()
            .payload,
    )
    .unwrap();
    edge.geom_reversed = true;
    let mut payload = edge.encode();
    let last = payload.len() - 1;
    payload[last] = 2; // EdgeRecord::decode accepts any non-zero byte.
    let raw = RawRecord::new(RecordKind::Edge, 7, payload);
    let row = encode_row(&raw).unwrap();
    assert_eq!(decode_row(&row).unwrap(), raw);

    // Malformed payloads fall back to raw rows and still roundtrip exactly.
    let junk = RawRecord::new(RecordKind::Geometry, 99, vec![0xff, 0x00, 0x01]);
    let row = encode_row(&junk).unwrap();
    assert_eq!(decode_row(&row).unwrap(), junk);

    // Compact 24-bit stable refs resolve through the target key context.
    let ctx = RowRefContext::from_records(&records);
    for record in &records {
        let compact = encode_row_with_context(record, &ctx).unwrap();
        assert_eq!(encode_row_with_context(record, &ctx).unwrap(), compact);
        assert!(!row_uses_full_refs(&compact).unwrap());
        let decoded = decode_row_with_context(&compact, &ctx).unwrap();
        assert_eq!(&decoded, record);
        assert_eq!(
            decode_row_key(&compact, &ctx).unwrap(),
            (record.kind, record.key)
        );
    }
    // An empty context cannot resolve compact edge/node references.
    let edge_row = records
        .iter()
        .filter(|r| r.kind == RecordKind::Edge)
        .map(|r| encode_row_with_context(r, &ctx).unwrap())
        .find(|row| row.len() > 8)
        .unwrap();
    assert!(decode_row_with_context(&edge_row, &RowRefContext::default()).is_err());
}

#[test]
fn row_pack_roundtrip_index_and_changes() {
    let records = sample_records();
    let pack = encode_row_pack(&records).unwrap();
    let header = parse_row_pack_header(&pack).unwrap();
    assert_eq!(header.record_count, records.len() as u64);
    let (decoded, summary) = decode_row_pack(&pack).unwrap();
    let mut sorted = records.clone();
    sort_records(&mut sorted);
    assert_eq!(decoded, sorted);
    assert_eq!(summary.root_hash, root_hash(&records).unwrap());
    assert_eq!(summary.file_sha256, sha256(&pack));
    assert_eq!(summary.counts, RecordCounts::from_records(&records));
    let resummary = row_pack_summary(&pack).unwrap();
    assert_eq!(resummary.root_hash, summary.root_hash);
    assert_eq!(resummary.file_sha256, summary.file_sha256);
    assert_eq!(resummary.counts, summary.counts);
    let redone = row_pack_summary(&encode_row_pack(&records).unwrap()).unwrap();
    assert_eq!(redone.root_hash, summary.root_hash);
    assert_eq!(redone.file_sha256, summary.file_sha256);

    let entries = row_pack_index(&pack).unwrap();
    let ctx = RowRefContext::from_index_entries(&entries);
    assert_eq!(entries.len(), records.len());
    for entry in &entries {
        let row = row_pack_row_bytes(&pack, &header, entry).unwrap();
        assert_eq!(row.len(), entry.len as usize);
        assert_eq!(row_content_hash(row), entry.content_hash);
        assert!(!row_uses_full_refs(row).unwrap());
        assert_eq!(decode_row_with_context(row, &ctx).unwrap().key, entry.key);
    }

    // Empty pack.
    let empty = encode_row_pack(&[]).unwrap();
    let (empty_records, empty_summary) = decode_row_pack(&empty).unwrap();
    assert!(empty_records.is_empty());
    assert_eq!(empty_summary.root_hash, root_hash(&[]).unwrap());
    assert_eq!(row_pack_index(&empty).unwrap().len(), 0);
}

#[test]
fn row_pack_malformed_inputs_rejected() {
    let records = sample_records();
    let pack = encode_row_pack(&records).unwrap();
    let header = parse_row_pack_header(&pack).unwrap();

    assert!(parse_row_pack_header(&pack[..10]).is_err());
    assert!(decode_row_pack(&[]).is_err());

    let mut bad = pack.clone();
    bad[0] ^= 1;
    assert!(parse_row_pack_header(&bad).is_err());

    let mut bad = pack.clone();
    bad[8] ^= 1; // version
    assert!(parse_row_pack_header(&bad).is_err());

    let mut bad = pack.clone();
    bad[12] ^= 1; // flags
    assert!(parse_row_pack_header(&bad).is_err());

    let mut bad = pack.clone();
    bad[16] ^= 1; // record count
    assert!(parse_row_pack_header(&bad).is_err());

    let mut bad = pack.clone();
    bad[ROW_PACK_HEADER_LEN] ^= 0x80; // corrupt index
    assert!(row_pack_index(&bad).is_err());
    assert!(decode_row_pack(&bad).is_err());

    let mut bad = pack.clone();
    bad[header.rows_offset as usize] ^= 0x01;
    assert!(decode_row_pack(&bad).is_err());
    assert_eq!(row_pack_index(&bad).unwrap().len(), records.len());

    let mut truncated = pack.clone();
    truncated.pop();
    assert!(decode_row_pack(&truncated).is_err());
    assert!(row_pack_summary(&truncated).is_err());

    let mut trailing = pack.clone();
    trailing.push(0);
    assert!(decode_row_pack(&trailing).is_err());

    assert!(decode_row(&[]).is_err());
    let good_row = encode_row(&records[0]).unwrap();
    let mut bad_row = good_row.clone();
    bad_row.push(0);
    assert!(decode_row(&bad_row).is_err());
    let name_record = records
        .iter()
        .find(|record| record.kind == RecordKind::Name)
        .unwrap();
    let mut bad_row = encode_row(name_record).unwrap();
    bad_row[0] |= 0xc0;
    assert!(decode_row(&bad_row).is_err());
    let mut bad_row = good_row.clone();
    bad_row[0] = (bad_row[0] & !0x07) | 7; // invalid kind
    assert!(decode_row(&bad_row).is_err());
}

#[test]
fn patch_diff_apply_and_verification() {
    let old = sample_records();
    let mut new = old.clone();
    // modify edge 10 speed, remove spatial, add a geometry/name derived record.
    for record in &mut new {
        if record.kind == RecordKind::Edge && record.key == 10 {
            let mut edge = EdgeRecord::decode(record.key, &record.payload).unwrap();
            edge.speed_kph = 50;
            record.payload = edge.encode();
        }
    }
    new.retain(|r| r.kind != RecordKind::Spatial);
    let extra_name = NameRecord {
        text: "Neuweg".to_string(),
    };
    let extra_key = content_key(b"name", extra_name.text.as_bytes());
    new.push(extra_name.raw(extra_key));

    let patch = diff_patch(&old, &new, "bb", "v2").unwrap();
    assert_eq!(patch.puts.len(), 2);
    assert_eq!(patch.deletes.len(), 1);
    let encoded = encode_patch(&patch).unwrap();
    let decoded = decode_patch(&encoded).unwrap();
    assert_eq!(decoded, patch);
    assert_eq!(
        encode_patch(&decoded).unwrap(),
        encoded,
        "deterministic patch encode"
    );

    let applied = apply_patch(&old, &patch).unwrap();
    let mut expected = new.clone();
    sort_records(&mut expected);
    assert_eq!(applied, expected);

    let base_pack = encode_row_pack(&old).unwrap();
    let target_pack = apply_patch_to_row_pack(&base_pack, &patch).unwrap();
    let (decoded_target, summary) = decode_row_pack(&target_pack).unwrap();
    assert_eq!(decoded_target, expected);
    assert_eq!(summary.root_hash, patch.router_records_root);
    assert_eq!(summary.file_sha256, patch.router_pack_sha256);
    assert_eq!(summary.counts, patch.target_counts);

    // Wrong base root rejected.
    assert!(apply_patch(&new, &patch).is_err());
    // Target mismatch rejected.
    let mut wrong = patch.clone();
    wrong.target_root[0] ^= 1;
    assert!(apply_patch(&old, &wrong).is_err());
    let mut wrong = patch.clone();
    wrong.target_counts.node += 1;
    assert!(apply_patch(&old, &wrong).is_err());
    // Missing deletion rejected.
    let mut wrong = patch.clone();
    wrong.deletes.push((RecordKind::Name, u64::MAX));
    wrong.source_root = None;
    assert!(apply_patch(&old, &wrong).is_err());
}

#[test]
fn patch_decode_malformed_inputs_rejected() {
    let old = sample_records();
    let mut new = old.clone();
    new.pop();
    let extra = NameRecord {
        text: "Extra".to_string(),
    };
    let extra_key = content_key(b"name", extra.text.as_bytes());
    new.push(extra.raw(extra_key));
    let patch = diff_patch(&old, &new, "bb", "v2").unwrap();
    let good = encode_patch(&patch).unwrap();

    assert!(decode_patch(&[]).is_err());
    assert!(decode_patch(&good[..10]).is_err());

    let mut bad = good.clone();
    bad[0] ^= 1;
    assert!(decode_patch(&bad).is_err());

    let mut bad = good.clone();
    bad[8] ^= 1;
    assert!(decode_patch(&bad).is_err());

    let mut bad = good.clone();
    bad[12] ^= 1;
    assert!(decode_patch(&bad).is_err());

    let mut truncated = good.clone();
    truncated.pop();
    assert!(decode_patch(&truncated).is_err());

    let mut trailing = good.clone();
    trailing.push(0);
    assert!(decode_patch(&trailing).is_err());

    // Corrupt target metadata root fails validation.
    let mut bad = good.clone();
    let root_offset = 8 + 4 + 4 + 32 + 32; // target_root
    bad[root_offset] ^= 1;
    assert!(decode_patch(&bad).is_err());

    // Duplicate put key rejected by encoder.
    let mut dup = patch.clone();
    dup.puts.push(dup.puts[0].clone());
    assert!(encode_patch(&dup).is_err());

    // Key both deleted and put rejected.
    let mut overlap = patch.clone();
    if !overlap.puts.is_empty() && !overlap.deletes.is_empty() {
        overlap
            .deletes
            .push((overlap.puts[0].kind, overlap.puts[0].key));
        assert!(encode_patch(&overlap).is_err());
    }
}

#[test]
fn patch_direct_any_to_any() {
    let old = sample_records();
    let mut mid = old.clone();
    mid.pop();
    let mut latest = mid.clone();
    let name = NameRecord {
        text: "Other".to_string(),
    };
    let key = content_key(b"name", name.text.as_bytes());
    latest.push(name.raw(key));

    // Old -> latest directly, with no intermediate hop.
    let direct = diff_patch(&old, &latest, "bb", "latest").unwrap();
    let applied = apply_patch(&old, &direct).unwrap();
    let mut expected = latest.clone();
    sort_records(&mut expected);
    assert_eq!(applied, expected);

    // Latest -> old reverse patch works too.
    let reverse = diff_patch(&latest, &old, "bb", "old").unwrap();
    let applied_reverse = apply_patch(&latest, &reverse).unwrap();
    let mut expected_old = old.clone();
    sort_records(&mut expected_old);
    assert_eq!(applied_reverse, expected_old);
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

fn build_smgc(strings: &[u8], houses: &[u8]) -> Vec<u8> {
    let mut strings_padded = strings.to_vec();
    while !strings_padded.len().is_multiple_of(4) {
        strings_padded.push(0);
    }
    let strings_off = 64u32;
    let places_off = strings_off + strings_padded.len() as u32;
    let aliases_off = places_off;
    let streets_off = aliases_off;
    let houses_off = streets_off;
    let mut payload = Vec::new();
    payload.extend_from_slice(&strings_padded);
    payload.extend_from_slice(houses);
    let crc = crc32_ieee(&payload);
    let mut out = Vec::with_capacity(64 + payload.len());
    out.extend_from_slice(b"SMGC");
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&strings_off.to_le_bytes());
    out.extend_from_slice(&(strings.len() as u32).to_le_bytes());
    out.extend_from_slice(&places_off.to_le_bytes());
    out.extend_from_slice(&aliases_off.to_le_bytes());
    out.extend_from_slice(&streets_off.to_le_bytes());
    out.extend_from_slice(&houses_off.to_le_bytes());
    out.extend_from_slice(&(houses.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    assert_eq!(out.len(), 64);
    out.extend_from_slice(&payload);
    out
}

#[test]
fn full_patch_tiles_geocoder_and_metadata_verification() {
    use scootie_router_format::scootiemap::*;
    use std::collections::BTreeMap;

    let old = sample_records();
    let mut new = old.clone();
    new.pop();
    let mut patch = diff_patch(&old, &new, "bb", "v2").unwrap();

    let old_tiles: BTreeMap<TileKey, [u8; 32]> = [
        (TileKey::new(8, 1, 1), sha256(b"old-a")),
        (TileKey::new(8, 1, 2), sha256(b"old-b")),
    ]
    .into_iter()
    .collect();
    let tile_put_key = TileKey::new(9, 5, 6);
    let mut new_tiles = old_tiles.clone();
    new_tiles.remove(&TileKey::new(8, 1, 2));
    new_tiles.insert(tile_put_key, sha256(b"new-tile-payload"));
    patch.tile_puts = vec![(tile_put_key, b"new-tile-payload".to_vec())];
    patch.tile_deletes = vec![TileKey::new(8, 1, 2)];
    patch.tiles_count = new_tiles.len() as u64;

    let old_bin = build_smgc(b"Berlin\0Scootieweg\0", &[1, 2, 3, 4, 5]);
    let new_bin = build_smgc(b"Berlin\0Neue Strasse\0", &[1, 2, 3, 4, 5, 6, 7]);
    let old_chunks = encode_geocoder_chunks(&old_bin).unwrap();
    let new_chunks = encode_geocoder_chunks(&new_bin).unwrap();
    let old_map: BTreeMap<(u8, u32), &ComponentChunk> = old_chunks
        .iter()
        .map(|c| ((c.section, c.ordinal), c))
        .collect();
    let new_map: BTreeMap<(u8, u32), &ComponentChunk> = new_chunks
        .iter()
        .map(|c| ((c.section, c.ordinal), c))
        .collect();
    patch.geocoder_put_chunks = new_chunks
        .iter()
        .filter(|c| {
            old_map
                .get(&(c.section, c.ordinal))
                .map(|old| old.sha256 != c.sha256)
                .unwrap_or(true)
        })
        .cloned()
        .collect();
    patch.geocoder_delete_chunks = old_chunks
        .iter()
        .filter(|c| !new_map.contains_key(&(c.section, c.ordinal)))
        .map(|c| (c.section, c.ordinal))
        .collect();
    patch.geocoder_chunks_count = new_chunks.len() as u64;
    patch.geocoder_bin_len = new_bin.len() as u64;
    patch.geocoder_bin_sha256 = sha256(&new_bin);
    patch.geocoder_root =
        compute_chunk_component_root(ComponentKind::Geocoder, &new_chunks).unwrap();
    patch.metadata = br#"{"region":"bb","version":"v2"}"#.to_vec();
    patch.metadata_sha256 = sha256(&patch.metadata);
    let tile_entries: Vec<(TileKey, [u8; 32])> = new_tiles.iter().map(|(k, d)| (*k, *d)).collect();
    patch.tile_root = compute_tile_component_root(&tile_entries).unwrap();
    patch.target_root = compute_image_root_from_parts(
        &patch.tile_root,
        &patch.router_root,
        &patch.geocoder_root,
        &patch.metadata_sha256,
        &patch.region,
        &patch.version,
    )
    .unwrap();
    let old_tile_entries: Vec<(TileKey, [u8; 32])> =
        old_tiles.iter().map(|(k, d)| (*k, *d)).collect();
    let old_tile_root = compute_tile_component_root(&old_tile_entries).unwrap();
    let old_geocoder_root =
        compute_chunk_component_root(ComponentKind::Geocoder, &old_chunks).unwrap();
    let old_metadata = br#"{"region":"bb","version":"v1"}"#;
    patch.source_root = Some(
        compute_image_root_from_parts(
            &old_tile_root,
            &patch.router_root,
            &old_geocoder_root,
            &sha256(old_metadata),
            "bb",
            "v1",
        )
        .unwrap(),
    );

    let mut canonical_patch = patch.clone();
    canonical_patch
        .geocoder_put_chunks
        .sort_by_key(|c| (c.section, c.ordinal));
    canonical_patch.geocoder_delete_chunks.sort_unstable();
    let encoded = encode_patch(&patch).unwrap();
    let decoded = decode_patch(&encoded).unwrap();
    assert_eq!(decoded, canonical_patch);
    assert_eq!(encode_patch(&decoded).unwrap(), encoded);

    let (got_chunks, got_bin) = apply_patch_to_geocoder_chunks(&old_chunks, &patch).unwrap();
    let mut normalized_new_chunks = new_chunks.clone();
    normalized_new_chunks.sort_by_key(|c| (c.section, c.ordinal));
    assert_eq!(got_chunks, normalized_new_chunks);
    assert_eq!(got_bin, new_bin);

    let got_tiles = apply_patch_to_tile_digests(&old_tiles, &patch).unwrap();
    assert_eq!(got_tiles, new_tiles);

    let base_pack = encode_row_pack(&old).unwrap();
    let target_pack = apply_patch_to_row_pack(&base_pack, &patch).unwrap();
    let (got_records, summary) = decode_row_pack(&target_pack).unwrap();
    let mut expected = new.clone();
    sort_records(&mut expected);
    assert_eq!(got_records, expected);
    assert_eq!(summary.file_sha256, patch.router_pack_sha256);
    assert_eq!(summary.root_hash, patch.router_records_root);

    // Metadata/root tampering rejected.
    let mut bad = patch.clone();
    bad.metadata.push(b'x');
    assert!(encode_patch(&bad).is_err());
    let mut bad = patch.clone();
    bad.target_root[0] ^= 1;
    assert!(encode_patch(&bad).is_err());
    let mut bad = patch.clone();
    bad.geocoder_bin_sha256[0] ^= 1;
    let err = apply_patch_to_geocoder_chunks(&old_chunks, &bad).unwrap_err();
    assert!(err.to_string().contains("geocoder.bin"));
    let mut bad = patch.clone();
    bad.tile_puts[0].1[0] ^= 1;
    let err = apply_patch_to_tile_digests(&old_tiles, &bad).unwrap_err();
    assert!(err.to_string().contains("tile"));
}

#[test]
fn edge_sign_records_roundtrip_through_row_pack_and_patch() {
    let signs = vec![
        EdgeSign {
            sign_type: sign_type::EXIT_NUMBER,
            is_route_number: false,
            tagged: false,
            text: "12".to_string(),
        },
        EdgeSign {
            sign_type: sign_type::GUIDE_TOWARD,
            is_route_number: false,
            tagged: true,
            text: "Grünheide; Süd".to_string(),
        },
    ];
    let sign_record = EdgeSignRecord {
        edge_key: 10,
        signs: signs.clone(),
    };
    let raw = sign_record.raw();
    assert_eq!(raw.kind, RecordKind::Name);
    assert_eq!(
        EdgeSignRecord::decode(&raw.payload).unwrap(),
        Some(sign_record)
    );
    // Older readers still see a valid UTF-8 NameRecord.
    let name = NameRecord::decode(&raw.payload).unwrap();
    assert_eq!(
        EdgeSignRecord::decode_text(&name.text).unwrap(),
        Some(EdgeSignRecord {
            edge_key: 10,
            signs,
        })
    );
    assert_eq!(EdgeSignRecord::decode_text("Hauptstraße").unwrap(), None);

    let mut old = sample_records();
    let mut new = old.clone();
    new.push(raw);
    sort_records(&mut old);
    sort_records(&mut new);
    let old_pack = encode_row_pack(&old).unwrap();
    let new_pack = encode_row_pack(&new).unwrap();
    let (decoded, _) = decode_row_pack(&new_pack).unwrap();
    assert_eq!(decoded, new);
    let patch = diff_patch(&old, &new, "bb", "v2").unwrap();
    let applied = apply_patch_to_row_pack(&old_pack, &patch).unwrap();
    let (applied_records, _) = decode_row_pack(&applied).unwrap();
    assert_eq!(applied_records, new);
}

#[test]
fn compact_patch_roundtrip_with_context_and_base() {
    let old = sample_records();
    let mut new = old.clone();
    for record in &mut new {
        if record.kind == RecordKind::Edge && record.key == 10 {
            let mut edge = EdgeRecord::decode(record.key, &record.payload).unwrap();
            edge.speed_kph = 55;
            record.payload = edge.encode();
        }
    }
    new.retain(|r| r.kind != RecordKind::Spatial);
    let extra = NameRecord {
        text: "Neuweg".to_string(),
    };
    let extra_key = content_key(b"name", extra.text.as_bytes());
    new.push(extra.raw(extra_key));

    let patch = diff_patch(&old, &new, "bb", "v2").unwrap();
    let ctx = RowRefContext::from_records(&new);
    let compact = encode_patch_with_context(&patch, &ctx).unwrap();
    assert_ne!(
        u32::from_le_bytes(compact[12..16].try_into().unwrap()) & 1,
        0
    );
    let decoded_ctx = decode_patch_with_context(&compact, &ctx).unwrap();
    assert_eq!(decoded_ctx, patch);
    let decoded_base = decode_patch_with_base(&compact, &old).unwrap();
    assert_eq!(decoded_base, patch);
    assert_eq!(
        encode_patch_with_context(&decoded_base, &ctx).unwrap(),
        compact
    );
    // Compact patch cannot be decoded without context/base.
    assert!(decode_patch(&compact).is_err());

    let applied = apply_patch_bytes(&old, &compact).unwrap();
    let mut expected = new.clone();
    sort_records(&mut expected);
    assert_eq!(applied, expected);

    let old_pack = encode_row_pack(&old).unwrap();
    let new_pack = apply_patch_bytes_to_row_pack(&old_pack, &compact).unwrap();
    let (records, summary) = decode_row_pack(&new_pack).unwrap();
    assert_eq!(records, expected);
    assert_eq!(summary.root_hash, patch.router_records_root);

    let bytes = diff_patch_bytes(&old, &new, "bb", "v2").unwrap();
    assert_eq!(bytes, compact);
}

#[test]
fn edge_metadata_fields_roundtrip_row_pack() {
    let mut records = sample_records();
    let name_token = NameRecord {
        text: "St. Marien-Straße".to_string(),
    };
    let token_key = content_key(b"name", name_token.text.as_bytes());
    records.push(name_token.raw(token_key));
    let edge_index = records
        .iter()
        .position(|r| r.kind == RecordKind::Edge && r.key == 10)
        .unwrap();
    let mut edge =
        EdgeRecord::decode(records[edge_index].key, &records[edge_index].payload).unwrap();
    edge.lane_count = 2;
    edge.name_consistency = 0b0101_0101;
    edge.names = vec![
        EdgeNameRef {
            key: edge.name_key,
            is_route_number: false,
        },
        EdgeNameRef {
            key: token_key,
            is_route_number: false,
        },
    ];
    records[edge_index] = edge.raw();
    sort_records(&mut records);

    for record in &records {
        let row = encode_row(record).unwrap();
        assert_eq!(decode_row(&row).unwrap(), *record);
    }
    let ctx = RowRefContext::from_records(&records);
    for record in &records {
        let row = encode_row_with_context(record, &ctx).unwrap();
        assert_eq!(decode_row_with_context(&row, &ctx).unwrap(), *record);
    }
    let pack = encode_row_pack(&records).unwrap();
    let (decoded, summary) = decode_row_pack(&pack).unwrap();
    assert_eq!(decoded, records);
    assert_eq!(summary.root_hash, root_hash(&records).unwrap());
}

#[test]
fn streaming_row_pack_copy_matches_decode_and_bucket_roots() {
    let records = sample_records();
    let pack = encode_row_pack(&records).unwrap();
    let (decoded, summary) = decode_row_pack(&pack).unwrap();

    let mut input = std::io::Cursor::new(&pack);
    let mut copied = Vec::new();
    let verified = verify_and_copy_row_pack(&mut input, 0, pack.len() as u64, &mut copied).unwrap();
    assert_eq!(copied, pack);
    assert_eq!(verified.summary.root_hash, summary.root_hash);
    assert_eq!(verified.summary.file_sha256, summary.file_sha256);
    assert_eq!(verified.summary.counts, summary.counts);
    assert_eq!(verified.bucket_roots, bucket_roots(&decoded));

    let mut truncated = pack.clone();
    truncated.pop();
    let mut input = std::io::Cursor::new(&truncated);
    let mut copied = Vec::new();
    assert!(verify_and_copy_row_pack(&mut input, 0, truncated.len() as u64, &mut copied).is_err());
}
