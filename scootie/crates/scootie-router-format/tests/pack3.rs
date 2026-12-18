use std::collections::HashSet;

use scootie_router_format::pack3::*;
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
        access_reverse: 258,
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

fn large_records(perturb_node: Option<usize>) -> Vec<RawRecord> {
    let n = 6000usize;
    let mut out = Vec::with_capacity(n * 5);
    let mut name_keys = Vec::with_capacity(n);
    for i in 0..n {
        let text = format!(
            "Street {i} district {} spur {}",
            (i as u64).wrapping_mul(2_654_435_761) % 97,
            (i as u64 * 37) % 1000
        );
        let key = content_key(b"name", text.as_bytes());
        name_keys.push(key);
        out.push(NameRecord { text }.raw(key));
    }
    let node_key = |i: usize| 1_000_000u64 + i as u64;
    for i in 0..=n {
        let mut lat = 520_000_000i32 + (i as i32) * 37;
        let lon = 90_000_000i32 + (i as i32) * 53;
        if perturb_node == Some(i) {
            lat += 1_000;
        }
        out.push(NodeRecord::new(node_key(i), lat, lon).raw());
    }
    let mut geom_keys = Vec::with_capacity(n);
    let mut edge_keys = Vec::with_capacity(n);
    for i in 0..n {
        let base_lat = 520_000_000 + (i as i32) * 37;
        let base_lon = 90_000_000 + (i as i32) * 53;
        let geom = GeometryRecord {
            points: vec![
                Point::new(base_lat, base_lon),
                Point::new(base_lat + 18, base_lon + 27),
                Point::new(base_lat + 37, base_lon + 53),
            ],
        };
        let payload = geom.encode();
        let key = content_key(b"geom", &payload);
        geom_keys.push(key);
        out.push(RawRecord::new(RecordKind::Geometry, key, payload));
    }
    for i in 0..n {
        let key = 2_000_000u64 + i as u64;
        edge_keys.push(key);
        let edge = EdgeRecord {
            key,
            from: node_key(i),
            to: node_key(i + 1),
            way_id: (i / 10) as u64 + 1,
            llindex: i as u32,
            name_key: name_keys[i],
            ref_key: NONE_KEY,
            names: Vec::new(),
            lane_count: 0,
            name_consistency: 0,
            geom_key: geom_keys[i],
            speed_kph: 30 + (i % 50) as u16,
            speed_limit_kph: 50,
            length_m: 100 + i as u32,
            grade_index: FLAT_GRADE_INDEX,
            road_class: road_class::RESIDENTIAL,
            use_type: use_type::ROAD,
            surface: surface::PAVED,
            density: 3,
            flags: 0,
            access_forward: 2031,
            access_reverse: 2031,
            geom_reversed: false,
        };
        out.push(edge.raw());
    }
    for cell in 0..50usize {
        let edges: Vec<u64> = edge_keys.iter().skip(cell * 40).take(40).copied().collect();
        let spatial = SpatialRecord {
            key: spatial_key(520 + cell as i32, 90 + cell as i32),
            edges,
        };
        out.push(spatial.raw());
    }
    for i in 0..20usize {
        let restriction = ViaRestrictionRecord {
            key: 3_000_000 + i as u64,
            kind: via_restriction_kind::NO,
            from_edges: vec![edge_keys[i]],
            via_edges: vec![edge_keys[(i + 1) % n]],
            to_edges: vec![edge_keys[(i + 2) % n]],
        };
        out.push(restriction.raw());
    }
    out
}

#[test]
fn pack3_roundtrips_small_and_file() {
    let records = sample_records();
    let encoded = encode_pack3(&records).unwrap();
    assert_eq!(encoded.summary.root_hash, root_hash(&records).unwrap());
    assert_eq!(encoded.summary.counts, RecordCounts::from_records(&records));

    let data = serialize_pack3(&encoded.chunks).unwrap();
    assert_eq!(encoded.summary.file_sha256, sha256(&data));
    let parsed = parse_pack3(&data).unwrap();
    assert_eq!(parsed, encoded.chunks);
    let (decoded, summary) = decode_pack3(&parsed).unwrap();
    assert_eq!(summary.root_hash, encoded.summary.root_hash);
    assert_eq!(summary.file_sha256, encoded.summary.file_sha256);
    assert_eq!(summary.counts, encoded.summary.counts);
    let mut expected = records.clone();
    sort_records(&mut expected);
    assert_eq!(decoded, expected);

    let dir = std::env::temp_dir().join(format!("scootie-pack3-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("base.pack3");
    write_pack3_file(&path, &encoded.chunks).unwrap();
    let chunks = read_pack3_chunks(&path).unwrap();
    assert_eq!(chunks, encoded.chunks);
    let (decoded, summary) = read_pack3_file(&path).unwrap();
    assert_eq!(summary.root_hash, encoded.summary.root_hash);
    assert_eq!(decoded, expected);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn pack3_large_roundtrip_determinism_and_locality() {
    let base_records = large_records(None);
    let first = encode_pack3(&base_records).unwrap();
    let second = encode_pack3(&base_records).unwrap();
    assert_eq!(first.chunks, second.chunks);
    assert_eq!(first.summary.root_hash, second.summary.root_hash);
    assert_eq!(first.summary.file_sha256, second.summary.file_sha256);
    assert_eq!(first.summary.counts, second.summary.counts);

    let data = serialize_pack3(&first.chunks).unwrap();
    let parsed = parse_pack3(&data).unwrap();
    let (decoded, summary) = decode_pack3(&parsed).unwrap();
    let mut expected = base_records.clone();
    sort_records(&mut expected);
    assert_eq!(decoded, expected);
    assert_eq!(summary.root_hash, first.summary.root_hash);
    assert_eq!(summary.counts.edge, 6000);

    let sections: HashSet<u8> = first.chunks.iter().map(|c| c.section).collect();
    assert_eq!(sections.len(), 6);
    let mut per_section = [0usize; 7];
    for chunk in &first.chunks {
        per_section[chunk.section as usize] += 1;
    }
    assert!(
        per_section.iter().skip(1).any(|&n| n > 1),
        "expected multi-chunk sections, got {per_section:?}"
    );

    let perturbed = large_records(Some(1000));
    let changed = encode_pack3(&perturbed).unwrap();
    assert_ne!(changed.summary.root_hash, first.summary.root_hash);
    let old_ids: HashSet<u64> = first.chunks.iter().map(|c| c.id).collect();
    let new_ids: HashSet<u64> = changed.chunks.iter().map(|c| c.id).collect();
    let shared = old_ids.intersection(&new_ids).count();
    assert_eq!(old_ids.len(), first.chunks.len());
    assert!(
        shared >= old_ids.len() - 4,
        "shared {shared} of {} old chunks",
        old_ids.len()
    );
    let old_raw: u64 = first.chunks.iter().map(|c| c.raw_len as u64).sum();
    let shared_raw: u64 = first
        .chunks
        .iter()
        .filter(|c| new_ids.contains(&c.id))
        .map(|c| c.raw_len as u64)
        .sum();
    assert!(shared_raw * 10 >= old_raw * 8);
}

#[test]
fn pack3_insertion_keeps_unrelated_chunks() {
    let base = sample_records();
    let old = encode_pack3(&base).unwrap();
    let mut with_insert = base.clone();
    with_insert.push(NodeRecord::new(7, 100, 200).raw());
    let new = encode_pack3(&with_insert).unwrap();
    assert_ne!(new.summary.root_hash, old.summary.root_hash);
    let old_ids: HashSet<u64> = old.chunks.iter().map(|c| c.id).collect();
    let new_ids: HashSet<u64> = new.chunks.iter().map(|c| c.id).collect();
    let shared = old_ids.intersection(&new_ids).count();
    assert!(
        shared >= old.chunks.len() - 2,
        "insertion changed too many chunks: shared {shared} of {}",
        old.chunks.len()
    );
    let mut expected = with_insert.clone();
    sort_records(&mut expected);
    assert_eq!(decode_pack3(&new.chunks).unwrap().0, expected);
}

#[test]
fn pack3_rejects_corruption_and_bad_metadata() {
    let records = large_records(None);
    let encoded = encode_pack3(&records).unwrap();
    let good = serialize_pack3(&encoded.chunks).unwrap();
    assert!(parse_pack3(&good[..good.len() - 1]).is_err());
    assert!(parse_pack3(&good[..19]).is_err());

    let mut bad_magic = good.clone();
    bad_magic[0] ^= 1;
    assert!(parse_pack3(&bad_magic).is_err());

    let mut bad_version = good.clone();
    bad_version[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(parse_pack3(&bad_version).is_err());

    let mut bad_flags = good.clone();
    bad_flags[16] ^= 1;
    assert!(parse_pack3(&bad_flags).is_err());

    let mut bad_payload = good.clone();
    let last = bad_payload.len() - 1;
    bad_payload[last] ^= 1;
    assert!(parse_pack3(&bad_payload).is_err());

    let mut bad_offset = good.clone();
    let entry0 = 20usize;
    bad_offset[entry0 + 24] ^= 1;
    assert!(parse_pack3(&bad_offset).is_err());

    let mut bad_reserved = good.clone();
    bad_reserved[entry0 + 17] ^= 1;
    assert!(parse_pack3(&bad_reserved).is_err());

    let mut duplicate_id = good.clone();
    let entry1 = 20usize + 64;
    let first_id: [u8; 8] = good[entry0..entry0 + 8].try_into().unwrap();
    duplicate_id[entry1..entry1 + 8].copy_from_slice(&first_id);
    assert!(parse_pack3(&duplicate_id).is_err());

    let mut duplicate_ordinal = good.clone();
    let chunk_count = u32::from_le_bytes(good[12..16].try_into().unwrap()) as usize;
    let mut duplicated = false;
    'outer: for i in 1..chunk_count {
        let base_i = 20 + i * 64;
        for j in 0..i {
            let base_j = 20 + j * 64;
            if good[base_i + 16] == good[base_j + 16] {
                let ord_j: [u8; 4] = good[base_j + 20..base_j + 24].try_into().unwrap();
                duplicate_ordinal[base_i + 20..base_i + 24].copy_from_slice(&ord_j);
                duplicated = true;
                break 'outer;
            }
        }
    }
    assert!(duplicated, "need two chunks in one section");
    assert!(parse_pack3(&duplicate_ordinal).is_err());

    let mut oversized = good.clone();
    oversized[entry0 + 8..entry0 + 12].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(parse_pack3(&oversized).is_err());

    let mut table_too_long = good.clone();
    table_too_long[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(parse_pack3(&table_too_long).is_err());

    let mut bad_chunks = encoded.chunks.clone();
    let first_byte = bad_chunks[0].bytes[0];
    bad_chunks[0].bytes[0] ^= 0xff;
    assert!(serialize_pack3(&bad_chunks).is_err());
    assert!(decode_pack3(&bad_chunks).is_err());
    bad_chunks[0].bytes[0] = first_byte;

    let mut noncontiguous = encoded.chunks.clone();
    for chunk in &mut noncontiguous {
        if chunk.section == 1 && chunk.ordinal == 0 {
            chunk.ordinal = 5;
        }
    }
    assert!(decode_pack3(&noncontiguous).is_err());

    let missing_section: Vec<Pack3Chunk> = encoded
        .chunks
        .iter()
        .filter(|c| c.section != 3)
        .cloned()
        .collect();
    assert!(decode_pack3(&missing_section).is_err());

    let mut no_id = encoded.chunks.clone();
    no_id[0].id = 0;
    assert!(serialize_pack3(&no_id).is_err());
}
