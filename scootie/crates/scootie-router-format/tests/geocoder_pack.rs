use std::fs;
use std::path::Path;

use scootie_router_format::geocoder_pack::*;
use scootie_router_format::patch;
use sha2::{Digest, Sha256};

/// Hash a canonical semantic decode of SMGC v1: places, aliases, streets, and
/// every house as `(housenumber, lat_e6, lon_e6)` with relative entries decoded
/// against their street centroid using the UI rounding rule.
fn semantic_smgc_hash(data: &[u8]) -> [u8; 32] {
    let u32_at = |off: usize| u32::from_le_bytes(data[off..off + 4].try_into().unwrap());
    let u16_at = |off: usize| u16::from_le_bytes(data[off..off + 2].try_into().unwrap());
    let i32_at = |off: usize| u32_at(off) as i32;
    assert_eq!(&data[..4], b"SMGC");
    let place_n = u32_at(16) as usize;
    let alias_n = u32_at(20) as usize;
    let street_n = u32_at(24) as usize;
    let strings_off = u32_at(32) as usize;
    let strings_len = u32_at(36) as usize;
    let places_off = u32_at(40) as usize;
    let aliases_off = u32_at(44) as usize;
    let streets_off = u32_at(48) as usize;
    let houses_off = u32_at(52) as usize;
    let mut h = Sha256::new();
    let s = |off: u32, len: u16| {
        &data[strings_off + off as usize..strings_off + off as usize + len as usize]
    };
    h.update(b"places");
    for i in 0..place_n {
        let o = places_off + i * 32;
        let name = s(u32_at(o), u16_at(o + 4));
        h.update((name.len() as u64).to_le_bytes());
        h.update(name);
        h.update(&data[o + 6..o + 8]);
        h.update(u32_at(o + 8).to_le_bytes());
        h.update(u32_at(o + 12).to_le_bytes());
        h.update(u32_at(o + 16).to_le_bytes());
        h.update(u32_at(o + 20).to_le_bytes());
        h.update(u32_at(o + 24).to_le_bytes());
        h.update(u32_at(o + 28).to_le_bytes());
    }
    h.update(b"aliases");
    for i in 0..alias_n {
        let o = aliases_off + i * 16;
        let norm = s(u32_at(o), u16_at(o + 4));
        let disp = s(u32_at(o + 8), u16_at(o + 6));
        h.update((norm.len() as u64).to_le_bytes());
        h.update(norm);
        h.update((disp.len() as u64).to_le_bytes());
        h.update(disp);
        h.update(u32_at(o + 12).to_le_bytes());
    }
    h.update(b"streets");
    for i in 0..street_n {
        let o = streets_off + i * 36;
        let norm = s(u32_at(o), u16_at(o + 4));
        let disp = s(u32_at(o + 8), u16_at(o + 6));
        let pc = s(u32_at(o + 12), u16_at(o + 16));
        h.update((norm.len() as u64).to_le_bytes());
        h.update(norm);
        h.update((disp.len() as u64).to_le_bytes());
        h.update(disp);
        h.update((pc.len() as u64).to_le_bytes());
        h.update(pc);
        h.update(u32_at(o + 20).to_le_bytes());
        h.update(u32_at(o + 24).to_le_bytes());
        let lat_e6 = i32_at(o + 20);
        let lon_e6 = i32_at(o + 24);
        let hn_off = u32_at(o + 28) as usize;
        let hn_len = u32_at(o + 32) as usize;
        if hn_len > 0 {
            let blob = &data[houses_off + hn_off..houses_off + hn_off + hn_len];
            let mut pos = 0usize;
            let mut count = 0u64;
            let mut shift = 0u32;
            loop {
                let b = blob[pos];
                pos += 1;
                count |= u64::from(b & 0x7f) << shift;
                if b & 0x80 == 0 {
                    break;
                }
                shift += 7;
            }
            let mut entries = Vec::new();
            for _ in 0..count {
                let hdr = blob[pos];
                pos += 1;
                let hn_len = (hdr & 0x7f) as usize;
                let hn = blob[pos..pos + hn_len].to_vec();
                pos += hn_len;
                if hdr & 0x80 != 0 {
                    let la = i32::from_le_bytes(blob[pos..pos + 4].try_into().unwrap());
                    let lo = i32::from_le_bytes(blob[pos + 4..pos + 8].try_into().unwrap());
                    pos += 8;
                    entries.push((hn, true, la, lo));
                } else {
                    let dla = i16::from_le_bytes(blob[pos..pos + 2].try_into().unwrap()) as i32;
                    let dlo = i16::from_le_bytes(blob[pos + 2..pos + 4].try_into().unwrap()) as i32;
                    pos += 4;
                    entries.push((hn, false, dla, dlo));
                }
            }
            let recover = |coord_e6: i32, _raws: &[i32]| -> i64 {
                let lo = i64::from(coord_e6.div_euclid(10));
                let rem = coord_e6.rem_euclid(10);
                if coord_e6 >= 0 {
                    if rem >= 5 {
                        lo + 1
                    } else {
                        lo
                    }
                } else if rem > 5 {
                    lo + 1
                } else {
                    lo
                }
            };
            let raw_lats: Vec<i32> = entries.iter().filter(|e| !e.1).map(|e| e.2).collect();
            let raw_lons: Vec<i32> = entries.iter().filter(|e| !e.1).map(|e| e.3).collect();
            let c_lat = recover(lat_e6, &raw_lats);
            let c_lon = recover(lon_e6, &raw_lons);
            h.update(count.to_le_bytes());
            for (hn, is_abs, a, b) in entries {
                h.update((hn.len() as u64).to_le_bytes());
                h.update(&hn);
                let la_e6 = if is_abs {
                    i64::from(a)
                } else {
                    (c_lat + i64::from(a)) * 10
                };
                let lo_e6 = if is_abs {
                    i64::from(b)
                } else {
                    (c_lon + i64::from(b)) * 10
                };
                h.update((la_e6 as i32).to_le_bytes());
                h.update((lo_e6 as i32).to_le_bytes());
            }
        }
    }
    let _ = strings_len;
    h.finalize().into()
}

const FIXTURES: [&str; 2] = [
    "/tmp/bb-march-full/stage/geocoder.bin",
    "/tmp/bb-latest-full/stage/geocoder.bin",
];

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

fn push_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// Minimal canonical SMGC v1 with one place, one alias, one street.
fn sample_smgc() -> Vec<u8> {
    let strings = b"TownmainMaintown";
    let strings_len = strings.len() as u32;
    let places_off = 64 + strings.len() as u32;
    let aliases_off = places_off + 32;
    let streets_off = aliases_off + 16;
    let houses_off = streets_off + 36;
    let houses = [1u8, 1, b'1', 0, 0, 0, 0];

    let mut places = Vec::new();
    push_u32(&mut places, 0); // name_off
    push_u16(&mut places, 4); // name_len
    places.push(8); // admin
    places.push(0); // flags
    push_u32(&mut places, 10); // population
    push_u32(&mut places, 1); // address_count
    push_u32(&mut places, 52520000i32 as u32); // lat
    push_u32(&mut places, 13400000i32 as u32); // lon
    push_u32(&mut places, 0); // street_start
    push_u32(&mut places, 1); // street_count

    let mut aliases = Vec::new();
    push_u32(&mut aliases, 12); // norm_off
    push_u16(&mut aliases, 4); // norm_len
    push_u16(&mut aliases, 4); // disp_len
    push_u32(&mut aliases, 0); // disp_off
    push_u32(&mut aliases, 0); // place_idx

    let mut streets = Vec::new();
    push_u32(&mut streets, 4); // norm_off
    push_u16(&mut streets, 4); // norm_len
    push_u16(&mut streets, 4); // disp_len
    push_u32(&mut streets, 8); // disp_off
    push_u32(&mut streets, 12); // pc_off: first empty intern before alias norm
    streets.push(0); // pc_len
    streets.push(0); // reserved1
    push_u16(&mut streets, 0); // reserved2
    push_u32(&mut streets, 52520000i32 as u32); // lat
    push_u32(&mut streets, 13400000i32 as u32); // lon
    push_u32(&mut streets, 0); // hn_off
    push_u32(&mut streets, 7); // hn_len

    let mut payload = Vec::new();
    payload.extend_from_slice(strings);
    payload.extend_from_slice(&places);
    payload.extend_from_slice(&aliases);
    payload.extend_from_slice(&streets);
    payload.extend_from_slice(&houses);
    let crc = crc32_ieee(&payload);
    let mut out = Vec::new();
    out.extend_from_slice(b"SMGC");
    push_u32(&mut out, 1);
    push_u32(&mut out, 0);
    push_u32(&mut out, crc);
    push_u32(&mut out, 1); // places
    push_u32(&mut out, 1); // aliases
    push_u32(&mut out, 1); // streets
    push_u32(&mut out, 1); // addresses
    push_u32(&mut out, 64); // strings_off
    push_u32(&mut out, strings_len);
    push_u32(&mut out, places_off);
    push_u32(&mut out, aliases_off);
    push_u32(&mut out, streets_off);
    push_u32(&mut out, houses_off);
    push_u32(&mut out, houses.len() as u32);
    push_u32(&mut out, 0);
    assert_eq!(out.len(), 64);
    out.extend_from_slice(&payload);
    out
}

#[test]
fn sample_smgc_roundtrip() {
    let smgc = sample_smgc();
    let pack = package_geocoder(&smgc).unwrap();
    assert_eq!(pack, encode_smgc_v1_to_pack(&smgc).unwrap());
    let summary = geocoder_pack_summary(&pack).unwrap();
    assert_eq!(
        summary.counts,
        GeocoderRecordCounts {
            place: 1,
            alias: 1,
            street: 1,
            house: 1,
        }
    );
    assert_eq!(
        semantic_smgc_hash(&materialize_smgc_v1(&pack).unwrap()),
        semantic_smgc_hash(&smgc)
    );
    let dir = std::env::temp_dir().join(format!("geocoder-fast-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pack_path = dir.join("geocoder.pack");
    let verified_path = dir.join("verified.bin");
    let fast_path = dir.join("fast.bin");
    std::fs::write(&pack_path, &pack).unwrap();
    materialize_smgc_v1_pack_file_to_file(&pack_path, &verified_path).unwrap();
    materialize_smgc_v1_pack_file_to_file_fast(&pack_path, &fast_path).unwrap();
    assert_eq!(
        std::fs::read(&verified_path).unwrap(),
        std::fs::read(&fast_path).unwrap()
    );
    std::fs::remove_dir_all(&dir).unwrap();
    let (records, decoded_summary) = decode_geocoder_row_pack(&pack).unwrap();
    assert_eq!(decoded_summary, summary);
    assert_eq!(records.len(), 4);
    let entries = geocoder_pack_index(&pack).unwrap();
    assert_eq!(entries.len(), 4);
    let header = parse_geocoder_pack_header(&pack).unwrap();
    for entry in &entries {
        let row = geocoder_pack_row_bytes(&pack, &header, entry).unwrap();
        assert!(!row.is_empty());
    }
}

#[test]
fn geocoder_pack_rejects_malformed_inputs() {
    let smgc = sample_smgc();
    let pack = package_geocoder(&smgc).unwrap();

    assert!(encode_smgc_v1_to_pack(&[]).is_err());
    assert!(encode_smgc_v1_to_pack(&smgc[..32]).is_err());
    let mut bad = smgc.clone();
    bad[0] ^= 1;
    assert!(encode_smgc_v1_to_pack(&bad).is_err());
    let mut bad = smgc.clone();
    bad[12] ^= 1;
    assert!(encode_smgc_v1_to_pack(&bad).is_err());
    let mut bad = smgc.clone();
    bad[64] ^= 0x80;
    assert!(encode_smgc_v1_to_pack(&bad).is_err());

    assert!(materialize_smgc_v1(&[]).is_err());
    assert!(materialize_smgc_v1(&pack[..100]).is_err());
    for offset in [0usize, 8, 16, 64, 100, 120, 159] {
        let mut bad = pack.clone();
        bad[offset] ^= 1;
        assert!(
            materialize_smgc_v1(&bad).is_err(),
            "expected corruption at offset {offset} to be rejected"
        );
    }
    let mut truncated = pack.clone();
    truncated.pop();
    assert!(materialize_smgc_v1(&truncated).is_err());
    let mut trailing = pack.clone();
    trailing.push(0);
    assert!(materialize_smgc_v1(&trailing).is_err());

    let mut bad_index = pack.clone();
    let header = parse_geocoder_pack_header(&pack).unwrap();
    let idx = header.index_offset as usize + 12;
    bad_index[idx] ^= 1;
    assert!(geocoder_pack_index(&bad_index).is_err());
    assert!(materialize_smgc_v1(&bad_index).is_err());
}

#[test]
fn geocoder_patch_row_wire_roundtrip_and_apply() {
    let smgc = sample_smgc();
    let old_pack = package_geocoder(&smgc).unwrap();
    let (mut records, summary) = decode_geocoder_row_pack(&old_pack).unwrap();
    let street_idx = records
        .iter()
        .position(|r| r.kind == GeocoderRecordKind::Street)
        .unwrap();
    let house_idx = records
        .iter()
        .position(|r| r.kind == GeocoderRecordKind::House)
        .unwrap();
    let mut street = decode_street_row(&records[street_idx].payload).unwrap();
    street.lat_e6 += 1;
    records[street_idx].payload = encode_street_row(&street).unwrap();
    let config = GeocoderPackConfig {
        smgc_flags: summary.smgc_flags,
        smgc_reserved: summary.smgc_reserved,
    };
    let new_pack = encode_geocoder_row_pack(&records, &config).unwrap();

    let mut patch = patch::diff_patch(&[], &[], "bb", "v2").unwrap();
    let new_summary =
        patch::populate_geocoder_pack_patch(&mut patch, &old_pack, &new_pack).unwrap();
    assert_eq!(patch.geocoder_puts.len(), 1);
    assert!(patch.geocoder_deletes.is_empty());
    assert_eq!(patch.geocoder_pack_counts, new_summary.counts);
    let encoded = patch::encode_patch(&patch).unwrap();
    let decoded = patch::decode_patch(&encoded).unwrap();
    assert_eq!(decoded.geocoder_pack_root, patch.geocoder_pack_root);
    assert_eq!(decoded.geocoder_puts, patch.geocoder_puts);
    assert_eq!(patch::encode_patch(&decoded).unwrap(), encoded);
    let applied = patch::apply_patch_to_geocoder_pack(&old_pack, &decoded).unwrap();
    assert_eq!(applied, new_pack);
    assert_eq!(
        materialize_smgc_v1(&applied).unwrap(),
        materialize_smgc_v1(&new_pack).unwrap()
    );

    let mut bad = decoded.clone();
    bad.geocoder_pack_root[0] ^= 1;
    assert!(patch::apply_patch_to_geocoder_pack(&old_pack, &bad).is_err());
    let mut bad = decoded.clone();
    bad.geocoder_pack_sha256[0] ^= 1;
    assert!(patch::apply_patch_to_geocoder_pack(&old_pack, &bad).is_err());
    let mut bad = decoded.clone();
    bad.geocoder_pack_counts.street += 1;
    assert!(patch::apply_patch_to_geocoder_pack(&old_pack, &bad).is_err());
    let mut bad = decoded.clone();
    bad.geocoder_pack_len += 1;
    assert!(patch::apply_patch_to_geocoder_pack(&old_pack, &bad).is_err());
    let mut bad = decoded.clone();
    bad.geocoder_pack_index_sha256[0] ^= 1;
    assert!(patch::apply_patch_to_geocoder_pack(&old_pack, &bad).is_err());

    let mut deleted_records = records.clone();
    deleted_records.remove(house_idx);
    let deleted_pack = encode_geocoder_row_pack(&deleted_records, &config).unwrap();
    let mut del_patch = patch::diff_patch(&[], &[], "bb", "v2").unwrap();
    patch::populate_geocoder_pack_patch(&mut del_patch, &new_pack, &deleted_pack).unwrap();
    assert_eq!(del_patch.geocoder_deletes.len(), 1);
    let del_encoded = patch::encode_patch(&del_patch).unwrap();
    let del_decoded = patch::decode_patch(&del_encoded).unwrap();
    assert_eq!(
        patch::apply_patch_to_geocoder_pack(&new_pack, &del_decoded).unwrap(),
        deleted_pack
    );
    materialize_smgc_v1(&deleted_pack).unwrap();
}
#[test]
fn bb_fixture_roundtrip_exact() {
    let mut seen = 0usize;
    for path in FIXTURES {
        if !Path::new(path).exists() {
            continue;
        }
        seen += 1;
        let smgc = fs::read(path).unwrap();
        let pack = encode_smgc_v1_to_pack(&smgc).unwrap();
        let summary = geocoder_pack_summary(&pack).unwrap();
        let out = materialize_smgc_v1(&pack).unwrap();
        assert_eq!(
            semantic_smgc_hash(&out),
            semantic_smgc_hash(&smgc),
            "fixture {path} semantic decode"
        );
        println!(
            "{path}: smgc={} pack={} places={} aliases={} streets={}",
            smgc.len(),
            pack.len(),
            summary.counts.place,
            summary.counts.alias,
            summary.counts.street
        );
    }
    if seen == 0 {
        eprintln!("BB geocoder fixtures not present; skipped fixture roundtrip");
    }
}

#[test]
fn bb_fixture_patch_diff_measure() {
    if !Path::new(FIXTURES[0]).exists() || !Path::new(FIXTURES[1]).exists() {
        eprintln!("BB geocoder fixtures not present; skipped delta measurement");
        return;
    }
    let old_bin = fs::read(FIXTURES[0]).unwrap();
    let new_bin = fs::read(FIXTURES[1]).unwrap();
    let old_pack = encode_smgc_v1_to_pack(&old_bin).unwrap();
    let new_pack = encode_smgc_v1_to_pack(&new_bin).unwrap();
    let diff = diff_geocoder_packs(&old_pack, &new_pack).unwrap();
    let put_bytes: usize = diff.puts.iter().map(|r| r.payload.len()).sum();
    let mut kind_puts = [0usize; 4];
    for r in &diff.puts {
        kind_puts[r.kind.index()] += 1;
    }
    let mut kind_dels = [0usize; 4];
    for (kind, _) in &diff.deletes {
        kind_dels[kind.index()] += 1;
    }
    println!(
        "geocoder delta: old_pack={} new_pack={} puts={} (place={} alias={} street={} house={}) deletes={} (place={} alias={} street={} house={}) put_payload_bytes={}",
        old_pack.len(),
        new_pack.len(),
        diff.puts.len(),
        kind_puts[0],
        kind_puts[1],
        kind_puts[2],
        kind_puts[3],
        diff.deletes.len(),
        kind_dels[0],
        kind_dels[1],
        kind_dels[2],
        kind_dels[3],
        put_bytes
    );
    assert_eq!(diff.new_summary, geocoder_pack_summary(&new_pack).unwrap());
    assert_eq!(diff.old_summary, geocoder_pack_summary(&old_pack).unwrap());
    let mut patch = patch::diff_patch(&[], &[], "bb", "latest").unwrap();
    patch::populate_geocoder_pack_patch(&mut patch, &old_pack, &new_pack).unwrap();
    let encoded = patch::encode_patch(&patch).unwrap();
    let decoded = patch::decode_patch(&encoded).unwrap();
    let applied = patch::apply_patch_to_geocoder_pack(&old_pack, &decoded).unwrap();
    assert_eq!(applied, new_pack);
    assert_eq!(
        semantic_smgc_hash(&materialize_smgc_v1(&applied).unwrap()),
        semantic_smgc_hash(&new_bin)
    );
    let mut deflate = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(9));
    use std::io::Write;
    deflate.write_all(&encoded).unwrap();
    let deflate9 = deflate.finish().unwrap();
    println!(
        "geocoder patch v3 encoded_bytes={} deflate9_bytes={} rows_puts={} rows_deletes={}",
        encoded.len(),
        deflate9.len(),
        decoded.geocoder_puts.len(),
        decoded.geocoder_deletes.len()
    );

    let v4_no_xor = patch::encode_patch_v4(&patch).unwrap();
    let xor_opts = patch::PatchV4Options {
        old_tiles: None,
        old_geocoder_pack: Some(&old_pack),
        geocoder_xor: true,
        ..Default::default()
    };
    let v4_xor = patch::encode_patch_v4_with_options(&patch, None, &xor_opts).unwrap();
    let v4_xor_decoded = patch::decode_patch(&v4_xor).unwrap();
    let v4_applied = patch::apply_patch_to_geocoder_pack(&old_pack, &v4_xor_decoded).unwrap();
    assert_eq!(v4_applied, new_pack);
    assert_eq!(patch::encode_patch_v4(&v4_xor_decoded).unwrap(), v4_xor);
    let v4_no_xor_decoded = patch::decode_patch(&v4_no_xor).unwrap();
    assert_eq!(
        patch::apply_patch_to_geocoder_pack(&old_pack, &v4_no_xor_decoded).unwrap(),
        new_pack
    );
    println!(
        "geocoder patch v4 no_xor_bytes={} xor_bytes={} rows_puts={} rows_deletes={}",
        v4_no_xor.len(),
        v4_xor.len(),
        v4_xor_decoded.geocoder_row_patches.len(),
        v4_xor_decoded.geocoder_deletes.len()
    );
}
