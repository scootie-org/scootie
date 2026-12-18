use scootie_router_format::*;

fn sample_records() -> Vec<RawRecord> {
    let name = NameRecord {
        text: "Hauptstraße".to_string(),
    };
    let name_key = content_key(b"name", name.text.as_bytes());
    let geom = GeometryRecord {
        points: vec![
            Point::new(525_000_000, 97_000_000),
            Point::new(525_001_000, 97_001_000),
        ],
    };
    let geom_key = content_key(b"geom", &geom.encode());
    let node_a = NodeRecord {
        key: 1001,
        lat_e7: 525_000_000,
        lon_e7: 97_000_000,
        density: 3,
        flags: node_flags::DRIVE_ON_RIGHT,
        incoming: vec![11],
        outgoing: vec![10],
        turn_matrix: vec![0x00, 0x05],
    };
    let node_b = NodeRecord {
        key: 1002,
        ..NodeRecord::new(1002, 525_001_000, 97_001_000)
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
        access_reverse: 2031,
        geom_reversed: false,
    };
    let spatial = SpatialRecord {
        key: spatial_key(52, 9),
        edges: vec![10],
    };
    let restriction = ViaRestrictionRecord {
        key: 5000,
        kind: via_restriction_kind::NO,
        from_edges: vec![10],
        via_edges: vec![11],
        to_edges: vec![12],
    };
    vec![
        edge.raw(),
        node_b.raw(),
        node_a.raw(),
        geom.raw(geom_key),
        name.raw(name_key),
        spatial.raw(),
        restriction.raw(),
    ]
}

#[test]
fn record_roundtrips_and_pack_manifest() {
    let records = sample_records();
    let mut sorted = records.clone();
    sort_records(&mut sorted);
    let stream = format!("{:?}", sorted);
    assert!(!stream.is_empty());

    for record in &records {
        match record.kind {
            RecordKind::Name => {
                let decoded = NameRecord::decode(&record.payload).unwrap();
                assert_eq!(decoded.raw(record.key), *record);
            }
            RecordKind::Node => {
                let decoded = NodeRecord::decode(record.key, &record.payload).unwrap();
                if !decoded.incoming.is_empty() && !decoded.outgoing.is_empty() {
                    let cell = decoded.turn(0, 0).unwrap();
                    assert!(cell.forbidden);
                    assert!(cell.edge_to_right);
                }
                assert_eq!(decoded.raw(), *record);
            }
            RecordKind::Edge => {
                let decoded = EdgeRecord::decode(record.key, &record.payload).unwrap();
                assert_eq!(decoded.raw(), *record);
                let mut legacy = decoded.clone();
                legacy.llindex = 0;
                let legacy_payload = legacy.encode();
                assert_eq!(
                    EdgeRecord::decode(record.key, &legacy_payload)
                        .unwrap()
                        .llindex,
                    0
                );
            }
            RecordKind::Geometry => {
                let decoded = GeometryRecord::decode(&record.payload).unwrap();
                assert_eq!(decoded.raw(record.key), *record);
            }
            RecordKind::ViaRestriction => {
                let decoded = ViaRestrictionRecord::decode(record.key, &record.payload).unwrap();
                assert_eq!(decoded.raw(), *record);
            }
            RecordKind::Spatial => {
                let decoded = SpatialRecord::decode(record.key, &record.payload).unwrap();
                assert_eq!(decoded.raw(), *record);
            }
        }
    }

    let dir = std::env::temp_dir().join(format!("scootie-format-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pack_path = dir.join("base.pack");
    let summary = write_base_pack(&pack_path, &records).unwrap();
    let (read_back, read_summary) = read_base_pack_files(&pack_path).unwrap();
    assert_eq!(read_summary.root_hash, summary.root_hash);
    assert_eq!(read_summary.counts.edge, 1);
    assert_eq!(read_back.len(), records.len());

    let manifest_path = dir.join("manifest.json");
    let manifest = manifest(
        "test",
        "v1",
        &"c".repeat(64),
        &"d".repeat(64),
        &read_back,
        &hex(&summary.file_sha256),
    )
    .unwrap();
    write_manifest(&manifest_path, &manifest).unwrap();
    let read_manifest = read_manifest(&manifest_path).unwrap();
    assert_eq!(read_manifest, manifest);
    assert_eq!(read_manifest.bucket_roots.len(), 6);
    assert_eq!(read_manifest.bucket_roots[0].len(), BUCKET_COUNT);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn initial_restriction_flags_survive_delta_and_compact_packs() {
    fn initial_flags(records: &[RawRecord]) -> u32 {
        let record = records
            .iter()
            .find(|record| record.kind == RecordKind::Edge && record.key == 10)
            .unwrap();
        EdgeRecord::decode(record.key, &record.payload)
            .unwrap()
            .flags
    }

    let mut records = sample_records();
    let edge = records
        .iter_mut()
        .find(|record| record.kind == RecordKind::Edge && record.key == 10)
        .unwrap();
    let mut parsed = EdgeRecord::decode(edge.key, &edge.payload).unwrap();
    parsed.flags |= edge_flags::INITIAL_RESTRICTIONS_VALID
        | edge_flags::INITIAL_START_RESTRICTION
        | edge_flags::INITIAL_END_RESTRICTION;
    *edge = parsed.raw();
    let expected = parsed.flags;
    assert_eq!(initial_flags(&records), expected);

    let delta = diff_records(&[], &records).unwrap();
    let decoded_delta = decode_delta(&encode_delta(&delta).unwrap()).unwrap();
    let applied = apply_delta(&[], &decoded_delta).unwrap();
    assert_eq!(initial_flags(&applied), expected);

    let packed = pack3::encode_pack3(&records).unwrap();
    let (decoded, _) = pack3::decode_pack3(&packed.chunks).unwrap();
    assert_eq!(initial_flags(&decoded), expected);

    let edge = records
        .iter()
        .find(|record| record.kind == RecordKind::Edge && record.key == 10)
        .unwrap();
    let row = row::encode_row(edge).unwrap();
    let decoded = row::decode_row(&row).unwrap();
    assert_eq!(initial_flags(&[decoded]), expected);
}

#[test]
fn delta_roundtrip_apply_and_corruption() {
    let old = sample_records();
    let mut new = old.clone();
    new.retain(|r| !(r.kind == RecordKind::Name));
    let edge = new.iter_mut().find(|r| r.kind == RecordKind::Edge).unwrap();
    let mut parsed = EdgeRecord::decode(edge.key, &edge.payload).unwrap();
    parsed.speed_kph = 50;
    *edge = parsed.raw();
    let added = NameRecord {
        text: "Ringstraße".to_string(),
    };
    let added_key = content_key(b"name", added.text.as_bytes());
    new.push(added.raw(added_key));

    let delta = diff_records(&old, &new).unwrap();
    let encoded = encode_delta(&delta).unwrap();
    let decoded = decode_delta(&encoded).unwrap();
    assert_eq!(decoded, delta);
    let applied = apply_delta(&old, &delta).unwrap();
    assert_eq!(applied, {
        let mut sorted = new.clone();
        sort_records(&mut sorted);
        sorted
    });

    let mut corrupt = encoded.clone();
    let last = corrupt.len() - 1;
    corrupt[last] ^= 0x55;
    assert!(decode_delta(&corrupt).is_err());

    let mut wrong_source = delta.clone();
    wrong_source.source_root[0] ^= 0xff;
    assert!(apply_delta(&old, &wrong_source).is_err());
}

#[test]
fn corrupt_record_counts_are_rejected_without_large_allocations() {
    let dir = std::env::temp_dir().join(format!(
        "scootie-format-corrupt-test-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    // Base pack header claims 2^32-1 records but has an empty body.
    let mut body = Vec::new();
    body.extend_from_slice(BASE_MAGIC);
    body.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    body.extend_from_slice(&u32::MAX.to_le_bytes());
    let mut pack = body.clone();
    pack.extend_from_slice(&sha256(&body));
    let pack_path = dir.join("huge-count.pack");
    std::fs::write(&pack_path, pack).unwrap();
    assert!(read_base_pack_files(&pack_path).is_err());

    // Delta header decompresses to a stream claiming 2^32-1 operations.
    let mut stream = Vec::new();
    stream.extend_from_slice(&u32::MAX.to_le_bytes());
    let compressed = compress_zlib(&stream).unwrap();
    let mut delta = Vec::new();
    delta.extend_from_slice(DELTA_MAGIC);
    delta.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    delta.extend_from_slice(&[0u8; 32]);
    delta.extend_from_slice(&[0u8; 32]);
    delta.push(DELTA_CODEC_ZLIB);
    delta.extend_from_slice(&[0u8; 3]);
    delta.extend_from_slice(&(stream.len() as u32).to_le_bytes());
    delta.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
    delta.extend_from_slice(&compressed);
    assert!(decode_delta(&delta).is_err());

    // A node payload claiming more u64 values than its remaining bytes must fail
    // before allocating the claimed vector.
    let mut node = Vec::new();
    node.extend_from_slice(&52_500_000i32.to_le_bytes());
    node.extend_from_slice(&9_700_000i32.to_le_bytes());
    node.push(0);
    node.extend_from_slice(&0u32.to_le_bytes());
    node.extend_from_slice(&u32::MAX.to_le_bytes());
    assert!(NodeRecord::decode(1, &node).is_err());

    // Geometry payload claiming more points than remaining bytes must fail.
    let mut geom = Vec::new();
    geom.extend_from_slice(&u32::MAX.to_le_bytes());
    assert!(GeometryRecord::decode(&geom).is_err());

    std::fs::remove_dir_all(&dir).ok();
}

fn derived_edge_key(way_id: u64, from: u64, to: u64, reversed: bool) -> u64 {
    let wb = way_id.to_le_bytes();
    let fb = from.to_le_bytes();
    let tb = to.to_le_bytes();
    let dir = [u8::from(reversed)];
    let ob = 0u32.to_le_bytes();
    stable_key(b"edge", &[&wb, &fb, &tb, &dir, &ob])
}

fn fix_pack_hash(bytes: &mut [u8]) {
    let body_end = bytes.len() - 32;
    let digest = sha256(&bytes[..body_end]);
    bytes[body_end..].copy_from_slice(&digest);
}

#[test]
fn compact_v2_derived_and_fallback_roundtrip_deterministic() {
    let name1 = NameRecord {
        text: "Hauptweg".to_string(),
    };
    let name1_key = content_key(b"name", name1.text.as_bytes());
    let ref1 = NameRecord {
        text: "K 42".to_string(),
    };
    let ref1_key = content_key(b"ref", ref1.text.as_bytes());
    let name_exc = NameRecord {
        text: "Sonderweg".to_string(),
    };
    let name_exc_key = 0x1234_5678_9abc_def0u64;

    let geom_points = vec![
        Point::new(525_000_000, 97_000_000),
        Point::new(525_000_300, 97_000_200),
        Point::new(525_001_000, 97_001_000),
    ];
    let geom1 = GeometryRecord {
        points: geom_points.clone(),
    };
    let geom1_key = content_key(b"geom", &geom1.encode());
    let geom2 = GeometryRecord {
        points: vec![
            Point::new(-10_000_000, 20_000_000),
            Point::new(-10_000_100, 20_000_100),
            Point::new(-10_000_200, 20_000_200),
        ],
    };
    let geom2_key = 9_999_999u64;
    let geom_zero = GeometryRecord { points: Vec::new() };
    let geom_zero_key = 5_555_555u64;
    let geom_one = GeometryRecord {
        points: vec![Point::new(1, -2)],
    };
    let geom_one_key = content_key(b"geom", &geom_one.encode());

    let e1_key = derived_edge_key(55, 100, 200, false);
    let e2_key = derived_edge_key(55, 200, 100, true);
    let e3_key = 777u64;
    let e4_key = derived_edge_key(56, 300, 999, false);

    let mut edges = vec![
        EdgeRecord {
            key: e1_key,
            from: 100,
            to: 200,
            way_id: 55,
            llindex: 7,
            name_key: name1_key,
            ref_key: ref1_key,
            names: Vec::new(),
            lane_count: 0,
            name_consistency: 0,
            geom_key: geom1_key,
            speed_kph: 30,
            speed_limit_kph: 50,
            length_m: 123,
            grade_index: FLAT_GRADE_INDEX,
            road_class: road_class::RESIDENTIAL,
            use_type: use_type::ROAD,
            surface: surface::PAVED,
            density: 4,
            flags: edge_flags::ONEWAY,
            access_forward: 0,
            access_reverse: 0,
            geom_reversed: false,
        },
        EdgeRecord {
            key: e2_key,
            from: 200,
            to: 100,
            way_id: 55,
            llindex: 7,
            name_key: name1_key,
            ref_key: NONE_KEY,
            names: Vec::new(),
            lane_count: 0,
            name_consistency: 0,
            geom_key: geom1_key,
            speed_kph: 30,
            speed_limit_kph: 50,
            length_m: 123,
            grade_index: FLAT_GRADE_INDEX,
            road_class: road_class::RESIDENTIAL,
            use_type: use_type::ROAD,
            surface: surface::PAVED,
            density: 4,
            flags: 0,
            access_forward: 0,
            access_reverse: 0,
            geom_reversed: true,
        },
        EdgeRecord {
            key: e3_key,
            from: 300,
            to: 999,
            way_id: 999_999,
            llindex: 9,
            name_key: 444_444,
            ref_key: 555_555,
            names: Vec::new(),
            lane_count: 0,
            name_consistency: 0,
            geom_key: 666_666,
            speed_kph: 50,
            speed_limit_kph: 255,
            length_m: 9999,
            grade_index: 7,
            road_class: road_class::SERVICE_OTHER,
            use_type: use_type::DRIVEWAY,
            surface: surface::GRAVEL,
            density: 9,
            flags: edge_flags::TOLL | edge_flags::BRIDGE,
            access_forward: 0,
            access_reverse: 0,
            geom_reversed: false,
        },
        EdgeRecord {
            key: e4_key,
            from: 300,
            to: 999,
            way_id: 56,
            llindex: 10,
            name_key: NONE_KEY,
            ref_key: NONE_KEY,
            names: Vec::new(),
            lane_count: 0,
            name_consistency: 0,
            geom_key: geom2_key,
            speed_kph: 35,
            speed_limit_kph: 0,
            length_m: 15,
            grade_index: 5,
            road_class: road_class::TERTIARY,
            use_type: use_type::RAMP,
            surface: surface::PAVED_ROUGH,
            density: 1,
            flags: 0,
            access_forward: 0,
            access_reverse: 0,
            geom_reversed: false,
        },
    ];
    edges.sort_by_key(|e| e.key);

    let node_keys_for = |node_key: u64| -> (Vec<u64>, Vec<u64>) {
        let incoming = edges
            .iter()
            .filter(|e| e.to == node_key)
            .map(|e| e.key)
            .collect();
        let outgoing = edges
            .iter()
            .filter(|e| e.from == node_key)
            .map(|e| e.key)
            .collect();
        (incoming, outgoing)
    };
    let (in100, out100) = node_keys_for(100);
    let (in200, out200) = node_keys_for(200);
    let mut node100 = NodeRecord::new(100, 525_000_000, 97_000_000);
    node100.density = 4;
    node100.flags = node_flags::DRIVE_ON_RIGHT;
    node100.incoming = in100;
    node100.outgoing = out100;
    node100.resize_turns();
    node100.set_turn(
        0,
        0,
        TurnCell {
            turn_type: turn_type::LEFT,
            stop_impact: 2,
            edge_to_right: true,
            edge_to_left: false,
            forbidden: false,
        },
    );
    let mut node200 = NodeRecord::new(200, 525_001_000, 97_001_000);
    node200.incoming = in200;
    node200.outgoing = out200;
    node200.resize_turns();
    // Deliberately inconsistent (unsorted + missing edge key) to exercise fallback.
    let mut node300 = NodeRecord::new(300, 525_002_000, 97_002_000);
    node300.incoming = vec![123_456_789, e3_key];
    node300.outgoing = vec![e4_key, e3_key];
    node300.resize_turns();
    node300.set_turn(
        0,
        1,
        TurnCell {
            turn_type: turn_type::RIGHT,
            stop_impact: 1,
            edge_to_right: false,
            edge_to_left: true,
            forbidden: true,
        },
    );

    let mut spatial_edges = vec![e1_key, e2_key, 123_456_789, e4_key];
    spatial_edges.reverse(); // unsorted list also exercises negative delta refs
    let spatial = SpatialRecord {
        key: spatial_key(52, 9),
        edges: spatial_edges,
    };
    let via = ViaRestrictionRecord {
        key: 424242,
        kind: via_restriction_kind::ONLY,
        from_edges: vec![e1_key],
        via_edges: vec![e2_key, 987_654_321],
        to_edges: vec![e4_key],
    };

    let mut records = vec![
        name1.raw(name1_key),
        ref1.raw(ref1_key),
        name_exc.raw(name_exc_key),
        node100.raw(),
        node200.raw(),
        node300.raw(),
        geom1.raw(geom1_key),
        geom2.raw(geom2_key),
        geom_zero.raw(geom_zero_key),
        geom_one.raw(geom_one_key),
        spatial.raw(),
        via.raw(),
    ];
    for edge in &edges {
        records.push(edge.raw());
    }

    let dir = std::env::temp_dir().join(format!(
        "scootie-format-v2-roundtrip-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let a = dir.join("a.pack");
    let b = dir.join("b.pack");
    let summary_a = write_base_pack(&a, &records).unwrap();
    let summary_b = write_base_pack(&b, &records).unwrap();
    let bytes_a = std::fs::read(&a).unwrap();
    let bytes_b = std::fs::read(&b).unwrap();
    assert_eq!(&bytes_a[..8], BASE_MAGIC_V2);
    assert_eq!(bytes_a, bytes_b, "v2 pack encoding must be deterministic");
    assert_eq!(summary_a.file_sha256, summary_b.file_sha256);
    assert_eq!(&bytes_a[bytes_a.len() - 32..], &summary_a.file_sha256);

    let (read_a, read_summary_a) = read_base_pack_files(&a).unwrap();
    let (read_b, read_summary_b) = read_base_pack_files(&b).unwrap();
    assert_eq!(read_a, read_b);
    assert_eq!(read_summary_a.root_hash, summary_a.root_hash);
    assert_eq!(read_summary_a.file_sha256, summary_a.file_sha256);
    assert_eq!(read_summary_a.counts, summary_a.counts);
    assert_eq!(read_summary_b.root_hash, read_summary_a.root_hash);
    assert_eq!(read_summary_b.file_sha256, read_summary_a.file_sha256);
    assert_eq!(read_summary_b.counts, read_summary_a.counts);

    let mut sorted = records.clone();
    sort_records(&mut sorted);
    assert_eq!(read_a, sorted);
    assert_eq!(summary_a.root_hash, root_hash(&records).unwrap());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn v2_corrupt_headers_counts_and_sections_are_rejected() {
    let records = sample_records();
    let dir =
        std::env::temp_dir().join(format!("scootie-format-v2-corrupt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let good_path = dir.join("good.pack");
    write_base_pack(&good_path, &records).unwrap();
    let good = std::fs::read(&good_path).unwrap();
    assert_eq!(&good[..8], BASE_MAGIC_V2);

    let check_bad = |name: &str, bytes: &[u8]| {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        assert!(
            read_base_pack_files(&path).is_err(),
            "{name} should have been rejected"
        );
    };

    // Corrupt trailing SHA-256.
    let mut wrong_hash = good.clone();
    let last = wrong_hash.len() - 1;
    wrong_hash[last] ^= 0xff;
    check_bad("wrong-hash.pack", &wrong_hash);

    // Bad magic.
    let mut bad_magic = good.clone();
    bad_magic[0] = b'X';
    check_bad("bad-magic.pack", &bad_magic);

    // Unsupported version with a valid trailing hash.
    let mut bad_version = good.clone();
    bad_version[8..12].copy_from_slice(&99u32.to_le_bytes());
    fix_pack_hash(&mut bad_version);
    check_bad("bad-version.pack", &bad_version);

    // Section count field claims thousands of sections.
    let mut bad_section_count = good.clone();
    bad_section_count[12..16].copy_from_slice(&9999u32.to_le_bytes());
    fix_pack_hash(&mut bad_section_count);
    check_bad("bad-section-count.pack", &bad_section_count);

    // Huge per-section record count (first entry starts at offset 24).
    let mut huge_count = good.clone();
    huge_count[28..36].copy_from_slice(&u64::MAX.to_le_bytes());
    fix_pack_hash(&mut huge_count);
    check_bad("huge-count.pack", &huge_count);

    // Record count larger than the declared uncompressed section payload.
    let mut count_gt_raw = good.clone();
    let raw_len = u64::from_le_bytes(count_gt_raw[36..44].try_into().unwrap());
    count_gt_raw[28..36].copy_from_slice(&(raw_len + 1).to_le_bytes());
    fix_pack_hash(&mut count_gt_raw);
    check_bad("count-gt-raw.pack", &count_gt_raw);

    // Unreasonable uncompressed section length.
    let mut huge_raw = good.clone();
    huge_raw[36..44].copy_from_slice(&(2_000_000_000u64).to_le_bytes());
    fix_pack_hash(&mut huge_raw);
    check_bad("huge-raw.pack", &huge_raw);

    // Section offset mismatch.
    let mut bad_offset = good.clone();
    let offset = u64::from_le_bytes(bad_offset[52..60].try_into().unwrap());
    bad_offset[52..60].copy_from_slice(&(offset + 1).to_le_bytes());
    fix_pack_hash(&mut bad_offset);
    check_bad("bad-offset.pack", &bad_offset);

    // Corrupt compressed section bytes (with a recomputed outer hash so the
    // zstd checksum/decoder has to catch it).
    let comp_len = u64::from_le_bytes(good[44..52].try_into().unwrap()) as usize;
    let offset = u64::from_le_bytes(good[52..60].try_into().unwrap()) as usize;
    assert!(comp_len > 8);
    let mut bad_compressed = good.clone();
    let flip = offset + comp_len / 2;
    bad_compressed[flip] ^= 0x5a;
    fix_pack_hash(&mut bad_compressed);
    check_bad("bad-compressed.pack", &bad_compressed);

    // Truncated files at several points.
    check_bad("truncated-header.pack", &good[..100]);
    check_bad("truncated-body.pack", &good[..good.len() - 50]);
    check_bad("truncated-hash.pack", &good[..good.len() - 1]);

    // Truncated compressed section referenced by a shortened header length.
    let mut short_section = good.clone();
    short_section[44..52].copy_from_slice(&((comp_len - 1) as u64).to_le_bytes());
    fix_pack_hash(&mut short_section);
    check_bad("short-section.pack", &short_section);

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn legacy_v1_pack_reader_still_works() {
    let mut records = sample_records();
    sort_records(&mut records);
    let mut stream = Vec::new();
    for rec in &records {
        stream.push(rec.kind as u8);
        stream.extend_from_slice(&rec.key.to_le_bytes());
        stream.extend_from_slice(&(rec.payload.len() as u32).to_le_bytes());
        stream.extend_from_slice(&rec.payload);
    }
    let mut file = Vec::new();
    file.extend_from_slice(BASE_MAGIC);
    file.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    file.extend_from_slice(&(records.len() as u32).to_le_bytes());
    file.extend_from_slice(&stream);
    let body_hash = sha256(&file);
    file.extend_from_slice(&body_hash);

    let dir = std::env::temp_dir().join(format!("scootie-format-legacy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("legacy.pack");
    std::fs::write(&path, &file).unwrap();
    let (read_back, summary) = read_base_pack_files(&path).unwrap();
    assert_eq!(read_back, records);
    assert_eq!(summary.root_hash, root_hash(&records).unwrap());
    assert_eq!(summary.file_sha256, body_hash);
    assert_eq!(summary.counts, RecordCounts::from_records(&records));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn compact_delta_all_kinds_references_and_determinism() {
    let name = NameRecord {
        text: "Delta Weg".to_string(),
    };
    let name_key = content_key(b"name", name.text.as_bytes());
    let ref_name = NameRecord {
        text: "L 1".to_string(),
    };
    let ref_key = content_key(b"ref", ref_name.text.as_bytes());
    let name_exc = NameRecord {
        text: "Exception".to_string(),
    };
    let name_exc_key = 0xdead_beef_cafe_babeu64;

    let geom = GeometryRecord {
        points: vec![
            Point::new(525_000_000, 97_000_000),
            Point::new(525_000_200, 97_000_100),
            Point::new(525_001_000, 97_001_000),
        ],
    };
    let geom_key = content_key(b"geom", &geom.encode());
    let geom_exc = GeometryRecord {
        points: vec![Point::new(1, 2), Point::new(3, 4)],
    };
    let geom_exc_key = 0x1111_2222_3333_4444u64;

    let e_key = derived_edge_key(77, 100, 200, false);
    let r_key = derived_edge_key(77, 200, 100, true);
    let e_exc_key = 555_555u64;
    let make_edge = |key, from, to, rev, geom_key, way_id| EdgeRecord {
        key,
        from,
        to,
        way_id,
        llindex: 41,
        name_key,
        ref_key,
        names: Vec::new(),
        lane_count: 0,
        name_consistency: 0,
        geom_key,
        speed_kph: 40,
        speed_limit_kph: 50,
        length_m: 321,
        grade_index: FLAT_GRADE_INDEX,
        road_class: road_class::RESIDENTIAL,
        use_type: use_type::ROAD,
        surface: surface::PAVED,
        density: 1,
        flags: edge_flags::ONEWAY,
        access_forward: 0,
        access_reverse: 0,
        geom_reversed: rev,
    };
    let e = make_edge(e_key, 100, 200, false, geom_key, 77);
    let r = make_edge(r_key, 200, 100, true, geom_key, 77);
    let e_exc = make_edge(e_exc_key, 100, 999, false, geom_exc_key, 88);

    let mut n100 = NodeRecord::new(100, 525_000_000, 97_000_000);
    n100.incoming = vec![r_key];
    n100.outgoing = vec![e_key];
    n100.resize_turns();
    let mut n200 = NodeRecord::new(200, 525_001_000, 97_001_000);
    n200.incoming = vec![e_key, e_exc_key];
    n200.outgoing = vec![r_key];
    n200.resize_turns();
    let mut n300 = NodeRecord::new(300, 525_002_000, 97_002_000);
    n300.incoming = vec![123_456_789, e_exc_key];
    n300.outgoing = vec![e_exc_key];
    n300.resize_turns();

    let via = ViaRestrictionRecord {
        key: 98765,
        kind: via_restriction_kind::NO,
        from_edges: vec![e_key],
        via_edges: vec![r_key, 42],
        to_edges: vec![e_exc_key],
    };
    let spatial = SpatialRecord {
        key: spatial_key(52, 9),
        edges: vec![e_key, e_exc_key, 43],
    };

    let new_records = vec![
        name.raw(name_key),
        ref_name.raw(ref_key),
        name_exc.raw(name_exc_key),
        n100.raw(),
        n200.raw(),
        n300.raw(),
        e.raw(),
        r.raw(),
        e_exc.raw(),
        geom.raw(geom_key),
        geom_exc.raw(geom_exc_key),
        via.raw(),
        spatial.raw(),
    ];
    let delta = diff_records(&[], &new_records).unwrap();
    assert!(delta.ops.iter().any(|op| matches!(op, DeltaOp::Put(_))));
    let encoded_a = encode_delta(&delta).unwrap();
    let encoded_b = encode_delta(&delta).unwrap();
    assert_eq!(
        encoded_a, encoded_b,
        "compact delta encoding must be deterministic"
    );
    assert_eq!(&encoded_a[..8], DELTA_MAGIC);
    assert_eq!(encoded_a[76], DELTA_CODEC_ZSTD);
    let decoded = decode_delta(&encoded_a).unwrap();
    assert_eq!(decoded, delta);
    let applied = apply_delta(&[], &decoded).unwrap();
    let mut sorted = new_records.clone();
    sort_records(&mut sorted);
    assert_eq!(applied, sorted);

    // Include deletes and record-key exceptions too.
    let old_records = sorted.clone();
    let mut changed = sorted.clone();
    changed.retain(|r| !(r.kind == RecordKind::Geometry && r.key == geom_exc_key));
    changed.push(
        NameRecord {
            text: "Brand New".to_string(),
        }
        .raw(0x9999_8888_7777_6666),
    );
    let delta2 = diff_records(&old_records, &changed).unwrap();
    let encoded2 = encode_delta(&delta2).unwrap();
    assert_eq!(decode_delta(&encoded2).unwrap(), delta2);
    let applied2 = apply_delta(&old_records, &delta2).unwrap();
    let mut changed_sorted = changed.clone();
    sort_records(&mut changed_sorted);
    assert_eq!(applied2, changed_sorted);
}

#[test]
fn compact_delta_corruption_and_legacy_codec_are_handled() {
    let mut old = sample_records();
    sort_records(&mut old);
    let mut new = old.clone();
    new.retain(|r| r.kind != RecordKind::Name);
    let delta = diff_records(&old, &new).unwrap();
    let encoded = encode_delta(&delta).unwrap();

    // Header/compressed corruption.
    let mut bad_magic = encoded.clone();
    bad_magic[0] = b'X';
    assert!(decode_delta(&bad_magic).is_err());

    let mut bad_codec = encoded.clone();
    bad_codec[76] = 9;
    assert!(decode_delta(&bad_codec).is_err());

    let mut huge_len = encoded.clone();
    huge_len[80..84].copy_from_slice(&2_000_000_000u32.to_le_bytes());
    assert!(decode_delta(&huge_len).is_err());

    let mut length_mismatch = encoded.clone();
    length_mismatch.pop();
    assert!(decode_delta(&length_mismatch).is_err());

    let mut bad_compressed = encoded.clone();
    let last = bad_compressed.len() - 1;
    bad_compressed[last] ^= 0x55;
    assert!(decode_delta(&bad_compressed).is_err());

    // Build a legacy codec=1 zlib/canonical stream and verify it still decodes.
    let mut stream = Vec::new();
    stream.extend_from_slice(&(delta.ops.len() as u32).to_le_bytes());
    for op in &delta.ops {
        match op {
            DeltaOp::Put(rec) => {
                stream.push(1);
                stream.push(rec.kind as u8);
                stream.extend_from_slice(&rec.key.to_le_bytes());
                stream.extend_from_slice(&(rec.payload.len() as u32).to_le_bytes());
                stream.extend_from_slice(&rec.payload);
            }
            DeltaOp::Delete { kind, key } => {
                stream.push(2);
                stream.push(*kind as u8);
                stream.extend_from_slice(&key.to_le_bytes());
                stream.extend_from_slice(&0u32.to_le_bytes());
            }
        }
    }
    let compressed = compress_zlib(&stream).unwrap();
    let mut legacy = Vec::new();
    legacy.extend_from_slice(DELTA_MAGIC);
    legacy.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    legacy.extend_from_slice(&delta.source_root);
    legacy.extend_from_slice(&delta.target_root);
    legacy.push(DELTA_CODEC_ZLIB);
    legacy.extend_from_slice(&[0u8; 3]);
    legacy.extend_from_slice(&(stream.len() as u32).to_le_bytes());
    legacy.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
    legacy.extend_from_slice(&compressed);
    assert_eq!(decode_delta(&legacy).unwrap(), delta);
}

#[test]
fn compact_v2_preserves_malformed_raw_payloads_via_fallback() {
    let records = vec![
        RawRecord::new(RecordKind::Name, 1, vec![0xff, 0xff]),
        RawRecord::new(RecordKind::Node, 2, vec![0x01]),
        RawRecord::new(RecordKind::Edge, 3, vec![0, 1, 2]),
        RawRecord::new(RecordKind::Geometry, 4, vec![1]),
        RawRecord::new(RecordKind::ViaRestriction, 5, Vec::new()),
        RawRecord::new(RecordKind::Spatial, 6, vec![9]),
    ];
    let dir = std::env::temp_dir().join(format!(
        "scootie-format-v2-malformed-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("malformed.pack");
    let summary = write_base_pack(&path, &records).unwrap();
    assert_eq!(summary.root_hash, root_hash(&records).unwrap());
    assert_eq!(summary.counts, RecordCounts::from_records(&records));
    let (read_back, read_summary) = read_base_pack_files(&path).unwrap();
    let mut sorted = records.clone();
    sort_records(&mut sorted);
    assert_eq!(read_back, sorted);
    assert_eq!(read_summary.root_hash, summary.root_hash);
    assert_eq!(read_summary.counts, summary.counts);
    std::fs::remove_dir_all(&dir).ok();
}
