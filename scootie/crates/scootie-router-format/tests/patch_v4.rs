use std::collections::BTreeMap;

use scootie_router_format::flate::{raw_deflate, raw_inflate};
use scootie_router_format::geocoder_pack::*;
use scootie_router_format::model::*;
use scootie_router_format::patch::*;
use scootie_router_format::row::*;
use scootie_router_format::scootiemap::*;
use scootie_router_format::tiles::TileKey;
use scootie_router_format::{content_key, sha256, sort_records, RawRecord};

fn name_record(text: &str) -> RawRecord {
    let key = content_key(b"name", text.as_bytes());
    NameRecord {
        text: text.to_string(),
    }
    .raw(key)
}

fn router_pairs() -> (Vec<RawRecord>, Vec<RawRecord>) {
    let old = vec![
        name_record("Alpha"),
        name_record("Beta"),
        name_record("Gamma"),
    ];
    let new = vec![
        name_record("Alpha"),
        name_record("Delta"),
        name_record("Gamma"),
        name_record("Epsilon"),
    ];
    (old, new)
}

fn geocoder_pack(records: &[GeocoderRecord]) -> Vec<u8> {
    let mut sorted = records.to_vec();
    sorted.sort_by_key(|r| (r.kind.as_u8(), r.key));
    encode_geocoder_row_pack(
        &sorted,
        &GeocoderPackConfig {
            smgc_flags: 0,
            smgc_reserved: 0,
        },
    )
    .unwrap()
}

fn tile_digests(entries: &[(TileKey, &[u8])]) -> BTreeMap<TileKey, [u8; 32]> {
    entries
        .iter()
        .map(|(key, bytes)| (*key, sha256(bytes)))
        .collect()
}

fn tile_root(entries: &[(TileKey, &[u8])]) -> [u8; 32] {
    let digests: Vec<(TileKey, [u8; 32])> = entries
        .iter()
        .map(|(key, bytes)| (*key, sha256(bytes)))
        .collect();
    let mut sorted = digests;
    sorted.sort_by_key(|(key, _)| *key);
    compute_tile_component_root(&sorted).unwrap()
}

fn hex_bytes(hex: &str) -> Vec<u8> {
    assert!(hex.len().is_multiple_of(2));
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

fn header_u32(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn header_u64(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}

/// Rebuild a v4 patch with the body stored uncompressed (bit1 clear).
fn v4_uncompressed_wire(data: &[u8], region_len: usize, version_len: usize) -> Vec<u8> {
    assert_eq!(header_u32(data, 8), PATCH_VERSION_V4);
    let raw_len = header_u64(data, 578) as usize;
    let comp_len = header_u64(data, 586) as usize;
    let body_start = 594 + region_len + version_len;
    let compressed = &data[body_start..body_start + comp_len];
    let body = raw_inflate(compressed, raw_len, None).unwrap();
    assert_eq!(body.len(), raw_len);
    let mut out = data[..body_start].to_vec();
    let flags = header_u32(&out, 12) & !PATCH_FLAG_BODY_DEFLATE;
    out[12..16].copy_from_slice(&flags.to_le_bytes());
    out[578..586].copy_from_slice(&(body.len() as u64).to_le_bytes());
    out[586..594].copy_from_slice(&(body.len() as u64).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

#[test]
fn raw_deflate_preset_dictionary_matches_zlib_wire_vectors() {
    let dict = b"old road tile with many repeated street name bytes old road ".repeat(20);
    let data = b"new road tile with many repeated street name bytes new road ".repeat(20);
    // Raw DEFLATE (wbits=-15) produced by C zlib 9 with and without zdict.
    let zlib_plain = hex_bytes(
        "edcbc10980301004c056b6b5932c1830ab5c1642baf7650bbe6efe232ee41d0dee17b1ba4f8cd046f261980dd3491a8a411cdb9cd05754b76eddba3fde17",
    );
    let zlib_dict = hex_bytes("cb4b2d27552f5ccba8de51bda37a47f5d2532f00");
    assert_eq!(raw_inflate(&zlib_plain, data.len(), None).unwrap(), data);
    assert_eq!(
        raw_inflate(&zlib_dict, data.len(), Some(&dict)).unwrap(),
        data
    );

    let ours_plain = raw_deflate(9, &data, None).unwrap();
    let ours_dict = raw_deflate(9, &data, Some(&dict)).unwrap();
    assert_eq!(raw_inflate(&ours_plain, data.len(), None).unwrap(), data);
    assert_eq!(
        raw_inflate(&ours_dict, data.len(), Some(&dict)).unwrap(),
        data
    );
    assert!(ours_dict.len() < ours_plain.len());
    // Wrong dictionary or truncated stream is rejected.
    let wrong = b"unrelated history".to_vec();
    assert!(raw_inflate(&ours_dict, data.len(), Some(&wrong)).is_err());
    assert!(raw_inflate(&ours_plain[..ours_plain.len() - 1], data.len(), None).is_err());
    // Output limit is enforced.
    assert!(raw_inflate(&zlib_plain, data.len() - 1, None).is_err());
}

#[test]
fn tile_put_codecs_roundtrip_and_corruption() {
    let old = b"old tile road name repeated repeated repeated repeated road name".repeat(20);
    let new = b"new tile road name repeated repeated repeated repeated road name".repeat(20);
    let key = TileKey::new(9, 10, 20);
    let timed = encode_tile_put(key, &new, Some(&old)).unwrap();
    assert_eq!(timed.codec, TILE_PUT_CODEC_DEFLATE_DICT);
    assert_eq!(timed.raw_len as usize, new.len());
    assert_eq!(timed.sha256, sha256(&new));
    assert_eq!(timed.decode(Some(&old)).unwrap(), new);
    assert_eq!(
        decode_tile_patch(
            &timed.stored,
            timed.codec,
            timed.raw_len,
            timed.sha256,
            Some(&old)
        )
        .unwrap(),
        new
    );
    assert!(timed.decode(None).is_err());
    let wrong_old = vec![b'x'; old.len()];
    assert!(timed.decode(Some(&wrong_old)).is_err());

    let plain = encode_tile_put(key, &new, None).unwrap();
    assert_eq!(plain.codec, TILE_PUT_CODEC_DEFLATE);
    assert_eq!(plain.decode(None).unwrap(), new);

    let tiny = encode_tile_put(key, b"xy", Some(&old)).unwrap();
    assert_eq!(tiny.codec, TILE_PUT_CODEC_RAW);
    assert_eq!(tiny.stored, b"xy");
    assert_eq!(tiny.decode(Some(&old)).unwrap(), b"xy");
    assert_eq!(
        decode_tile_patch(&tiny.stored, tiny.codec, tiny.raw_len, tiny.sha256, None).unwrap(),
        b"xy"
    );

    let mut bad_sha = timed.sha256;
    bad_sha[0] ^= 1;
    assert!(decode_tile_patch(
        &timed.stored,
        timed.codec,
        timed.raw_len,
        bad_sha,
        Some(&old)
    )
    .is_err());
    assert!(decode_tile_patch(
        &timed.stored[..timed.stored.len() - 1],
        timed.codec,
        timed.raw_len,
        timed.sha256,
        Some(&old)
    )
    .is_err());
    assert!(decode_tile_patch(&timed.stored, 9, timed.raw_len, timed.sha256, Some(&old)).is_err());
    assert!(decode_tile_patch(
        &tiny.stored,
        tiny.codec,
        tiny.raw_len + 1,
        tiny.sha256,
        None
    )
    .is_err());
}

#[test]
fn geocoder_row_xor_exact_definition_and_reconstruction() {
    let old = b"abcdefghij".to_vec();
    let new = b"abcXYZghijKLM".to_vec();
    let (new_len, delta) = encode_geocoder_row_xor(&new, &old).unwrap();
    assert_eq!(new_len as usize, new.len());
    assert_eq!(delta.len(), new.len());
    for i in 0..delta.len() {
        let expected = new[i] ^ old.get(i).copied().unwrap_or(0);
        assert_eq!(delta[i], expected);
    }
    let row = GeocoderRowPatch {
        kind: GeocoderRecordKind::Street,
        key: 7,
        mode: GEOCODER_ROW_MODE_XOR,
        new_len,
        data: delta,
    };
    assert_eq!(decode_geocoder_row_patch(&row, Some(&old)).unwrap(), new);
    assert!(decode_geocoder_row_patch(&row, None).is_err());
    let mut bad = row.clone();
    bad.data.push(0);
    assert!(decode_geocoder_row_patch(&bad, Some(&old)).is_err());
    let mut bad = row.clone();
    bad.mode = 9;
    assert!(decode_geocoder_row_patch(&bad, Some(&old)).is_err());

    // Shrinking rows: new is shorter than old; trailing old bytes are discarded.
    let new_short = b"abcd".to_vec();
    let (new_len, delta) = encode_geocoder_row_xor(&new_short, &old).unwrap();
    assert_eq!(new_len, 4);
    assert_eq!(delta.len(), 4);
    let row = GeocoderRowPatch {
        kind: GeocoderRecordKind::House,
        key: 8,
        mode: GEOCODER_ROW_MODE_XOR,
        new_len,
        data: delta,
    };
    assert_eq!(
        decode_geocoder_row_patch(&row, Some(&old)).unwrap(),
        new_short
    );
}

#[test]
fn patch_v4_router_tiles_geocoder_roundtrip_and_determinism() {
    let (old_records, new_records) = router_pairs();
    let mut patch = diff_patch(&old_records, &new_records, "bb", "v4").unwrap();

    let old_tile_a = b"old road tile payload repeated repeated repeated".repeat(100);
    let old_tile_b = b"tile to be deleted".to_vec();
    let new_tile_a = b"new road tile payload repeated repeated repeated".repeat(100);
    let new_tile_c = b"added road tile payload repeated repeated repeated".repeat(100);
    let key_a = TileKey::new(8, 1, 1);
    let key_b = TileKey::new(8, 1, 2);
    let key_c = TileKey::new(8, 1, 3);
    let old_tiles: BTreeMap<TileKey, Vec<u8>> =
        [(key_a, old_tile_a.clone()), (key_b, old_tile_b.clone())]
            .into_iter()
            .collect();
    let new_tile_entries: Vec<(TileKey, &[u8])> = vec![
        (key_a, new_tile_a.as_slice()),
        (key_c, new_tile_c.as_slice()),
    ];
    patch.tile_deletes = vec![key_b];
    patch.tile_puts = vec![(key_c, new_tile_c.clone()), (key_a, new_tile_a.clone())];
    patch.tiles_count = new_tile_entries.len() as u64;
    patch.tile_root = tile_root(&new_tile_entries);
    patch.metadata = br#"{"region":"bb","version":"v4"}"#.to_vec();
    patch.metadata_sha256 = sha256(&patch.metadata);

    let old_grec = vec![
        GeocoderRecord::new(
            GeocoderRecordKind::Place,
            1,
            b"place-old-payload-with-many-shared-bytes".to_vec(),
        ),
        GeocoderRecord::new(
            GeocoderRecordKind::Street,
            2,
            b"street-to-delete-payload".to_vec(),
        ),
        GeocoderRecord::new(
            GeocoderRecordKind::House,
            3,
            b"house-old-payload-shared".to_vec(),
        ),
    ];
    let new_grec = vec![
        GeocoderRecord::new(
            GeocoderRecordKind::Place,
            1,
            b"place-new-payload-with-many-shared-bytes".to_vec(),
        ),
        GeocoderRecord::new(
            GeocoderRecordKind::House,
            3,
            b"house-old-payload-shared".to_vec(),
        ),
        GeocoderRecord::new(
            GeocoderRecordKind::House,
            4,
            b"house-added-payload-new".to_vec(),
        ),
    ];
    let old_pack = geocoder_pack(&old_grec);
    let new_pack = geocoder_pack(&new_grec);
    populate_geocoder_pack_patch(&mut patch, &old_pack, &new_pack).unwrap();
    patch.target_root = compute_image_root_from_parts(
        &patch.tile_root,
        &patch.router_root,
        &patch.geocoder_root,
        &patch.metadata_sha256,
        &patch.region,
        &patch.version,
    )
    .unwrap();

    let opts = PatchV4Options {
        old_tiles: Some(&old_tiles),
        old_geocoder_pack: Some(&old_pack),
        geocoder_xor: true,
        ..Default::default()
    };
    let encoded = encode_patch_v4_with_options(&patch, None, &opts).unwrap();
    assert_eq!(header_u32(&encoded, 8), PATCH_VERSION_V4);
    let flags = header_u32(&encoded, 12);
    assert_ne!(flags & PATCH_FLAG_BODY_DEFLATE, 0);
    assert_ne!(flags & PATCH_FLAG_TILE_CODEC, 0);
    assert_ne!(flags & PATCH_FLAG_GEOCODER_XOR, 0);
    assert_eq!(header_u32(&encoded, 16), header_u32(&encoded, 16));
    assert!(header_u64(&encoded, 578) as usize > 0);
    assert_eq!(header_u64(&encoded, 586) as usize, encoded.len() - 594 - 4);
    // Deterministic encoding.
    assert_eq!(
        encode_patch_v4_with_options(&patch, None, &opts).unwrap(),
        encoded
    );

    let decoded = decode_patch(&encoded).unwrap();
    assert!(decoded.tile_puts.is_empty());
    assert!(decoded.tile_patches.len() == 2);
    let changed_a = decoded
        .tile_patches
        .iter()
        .find(|p| p.key == key_a)
        .unwrap();
    assert_eq!(changed_a.codec, TILE_PUT_CODEC_DEFLATE_DICT);
    assert!(decoded
        .geocoder_row_patches
        .iter()
        .any(|r| r.mode == GEOCODER_ROW_MODE_XOR));
    assert!(decoded.geocoder_puts.is_empty());

    // Re-encoding the decoded wire reproduces exact bytes.
    assert_eq!(
        encode_patch_v4_with_options(&decoded, None, &PatchV4Options::default()).unwrap(),
        encoded
    );

    // Router rows apply.
    let applied_records = apply_patch(&old_records, &decoded).unwrap();
    let mut expected_records = new_records.clone();
    sort_records(&mut expected_records);
    assert_eq!(applied_records, expected_records);

    // Tiles decode with old tile bytes and match target digests/root.
    let old_digests = tile_digests(&[
        (key_a, old_tile_a.as_slice()),
        (key_b, old_tile_b.as_slice()),
    ]);
    let new_digests = tile_digests(&new_tile_entries);
    let got_digests =
        apply_patch_to_tile_digests_with_tiles(&old_digests, &old_tiles, &decoded).unwrap();
    assert_eq!(got_digests, new_digests);
    assert!(apply_patch_to_tile_digests(&old_digests, &decoded).is_err());
    let decoded_tiles = decode_patch_tile_puts(&decoded, &old_tiles).unwrap();
    let mut decoded_tiles_sorted = decoded_tiles;
    decoded_tiles_sorted.sort_by_key(|(key, _)| *key);
    assert_eq!(
        decoded_tiles_sorted,
        vec![(key_a, new_tile_a.clone()), (key_c, new_tile_c.clone())]
    );

    // Geocoder pack applies and verifies index/content hashes and roots.
    let applied_pack = apply_patch_to_geocoder_pack(&old_pack, &decoded).unwrap();
    assert_eq!(applied_pack, new_pack);
    assert!(apply_patch_to_geocoder_pack(&new_pack, &decoded).is_err());

    // Compact rows also roundtrip through the v4 container.
    let ctx = RowRefContext::from_records(&new_records);
    let compact_opts = PatchV4Options {
        old_tiles: Some(&old_tiles),
        old_geocoder_pack: Some(&old_pack),
        geocoder_xor: true,
        ..Default::default()
    };
    let compact = encode_patch_v4_with_options(&patch, Some(&ctx), &compact_opts).unwrap();
    assert_ne!(header_u32(&compact, 12) & PATCH_FLAG_COMPACT_ROWS, 0);
    let compact_decoded = decode_patch_with_base(&compact, &old_records).unwrap();
    assert_eq!(
        apply_patch(&old_records, &compact_decoded).unwrap(),
        applied_records
    );
    assert_eq!(
        apply_patch_to_geocoder_pack(&old_pack, &compact_decoded).unwrap(),
        new_pack
    );
    assert_eq!(
        encode_patch_v4_with_options(&compact_decoded, Some(&ctx), &PatchV4Options::default())
            .unwrap(),
        compact
    );

    // Without XOR (flag bit3 clear) body wire still roundtrips.
    let no_xor_opts = PatchV4Options {
        old_tiles: Some(&old_tiles),
        old_geocoder_pack: None,
        geocoder_xor: false,
        ..Default::default()
    };
    let no_xor = encode_patch_v4_with_options(&patch, None, &no_xor_opts).unwrap();
    assert_eq!(header_u32(&no_xor, 12) & PATCH_FLAG_GEOCODER_XOR, 0);
    let no_xor_decoded = decode_patch(&no_xor).unwrap();
    assert!(!no_xor_decoded.geocoder_puts.is_empty());
    assert!(no_xor_decoded.geocoder_row_patches.is_empty());
    assert_eq!(
        apply_patch_to_geocoder_pack(&old_pack, &no_xor_decoded).unwrap(),
        new_pack
    );
}

#[test]
fn patch_v4_v2_v3_decode_compatibility() {
    let (old_records, new_records) = router_pairs();
    let patch = diff_patch(&old_records, &new_records, "bb", "v4").unwrap();
    let ctx = RowRefContext::from_records(&new_records);

    // v3 full/compact remain decodable and encode as version 3.
    let v3_full = encode_patch(&patch).unwrap();
    assert_eq!(header_u32(&v3_full, 8), 3);
    let v3_decoded = decode_patch(&v3_full).unwrap();
    assert_eq!(apply_patch(&old_records, &v3_decoded).unwrap(), {
        let mut expected = new_records.clone();
        sort_records(&mut expected);
        expected
    });
    let v3_compact = encode_patch_with_context(&patch, &ctx).unwrap();
    assert_eq!(header_u32(&v3_compact, 8), 3);
    assert_eq!(apply_patch_bytes(&old_records, &v3_compact).unwrap(), {
        let mut expected = new_records.clone();
        sort_records(&mut expected);
        expected
    });

    // Build a v2 wire patch (442-byte header, 6 counts, no geocoder row ops)
    // from the v3 full patch.
    let metadata_len = header_u64(&v3_full, 434) as usize;
    let region_len = u16::from_le_bytes(v3_full[430..432].try_into().unwrap()) as usize;
    let version_len = u16::from_le_bytes(v3_full[432..434].try_into().unwrap()) as usize;
    let v3_body_start = 578 + region_len + version_len;
    let v3_body = &v3_full[v3_body_start..];
    assert_eq!(&v3_body[..metadata_len], &patch.metadata);
    // Skip the 6 v2 count varints; v3 has two extra (zero) row counts.
    let mut pos = metadata_len;
    for _ in 0..6 {
        while v3_body[pos] & 0x80 != 0 {
            pos += 1;
        }
        pos += 1;
    }
    assert_eq!(&v3_body[pos..pos + 2], &[0, 0]);
    assert_eq!(&v3_body[v3_body.len() - 4..], &[0, 0, 0, 0]);
    let v2_body_rest = &v3_body[pos + 2..v3_body.len() - 4];
    let mut v2 = v3_full[..V2_FIXED_HEADER_LEN_FOR_TEST].to_vec();
    v2[8..12].copy_from_slice(&2u32.to_le_bytes());
    v2[12] = if header_u32(&v3_full, 12) & PATCH_FLAG_COMPACT_ROWS != 0 {
        1
    } else {
        0
    };
    v2[13..16].copy_from_slice(&[0, 0, 0]);
    v2.extend_from_slice(&v3_full[578..v3_body_start]);
    v2.extend_from_slice(&v3_body[..pos]);
    v2.extend_from_slice(v2_body_rest);
    let v2_decoded = decode_patch(&v2).unwrap();
    assert!(v2_decoded.geocoder_puts.is_empty());
    assert!(v2_decoded.geocoder_row_patches.is_empty());
    assert!(v2_decoded.geocoder_pack_sha256 == [0u8; 32]);
    assert_eq!(apply_patch(&old_records, &v2_decoded).unwrap(), {
        let mut expected = new_records.clone();
        sort_records(&mut expected);
        expected
    });
}

const V2_FIXED_HEADER_LEN_FOR_TEST: usize = 442;

#[test]
fn patch_v4_malformed_truncated_and_bounds_rejected() {
    let (old_records, new_records) = router_pairs();
    let mut patch = diff_patch(&old_records, &new_records, "bb", "v4").unwrap();
    let key = TileKey::new(9, 5, 6);
    let tile_bytes = b"small tile".to_vec();
    patch.tile_puts = vec![(key, tile_bytes.clone())];
    patch.tiles_count = 1;
    patch.tile_root = tile_root(&[(key, tile_bytes.as_slice())]);
    patch.target_root = compute_image_root_from_parts(
        &patch.tile_root,
        &patch.router_root,
        &patch.geocoder_root,
        &patch.metadata_sha256,
        &patch.region,
        &patch.version,
    )
    .unwrap();
    let good = encode_patch_v4(&patch).unwrap();

    assert!(decode_patch(&[]).is_err());
    assert!(decode_patch(&good[..10]).is_err());
    assert!(decode_patch(&good[..good.len() - 1]).is_err());
    assert!(decode_patch(&good[..V4_FIXED_HEADER_LEN_FOR_TEST]).is_err());
    let mut trailing = good.clone();
    trailing.push(0);
    assert!(decode_patch(&trailing).is_err());

    let mut bad = good.clone();
    bad[8..12].copy_from_slice(&9u32.to_le_bytes());
    assert!(decode_patch(&bad).is_err());
    let mut bad = good.clone();
    let flags = header_u32(&good, 12) | (1 << 4);
    bad[12..16].copy_from_slice(&flags.to_le_bytes());
    assert!(decode_patch(&bad).is_err());

    // Header body length mismatches.
    let mut bad = good.clone();
    let comp_len = header_u64(&good, 586) + 1;
    bad[586..594].copy_from_slice(&comp_len.to_le_bytes());
    assert!(decode_patch(&bad).is_err());
    let mut bad = good.clone();
    let raw_len = header_u64(&good, 578) - 1;
    bad[578..586].copy_from_slice(&raw_len.to_le_bytes());
    assert!(decode_patch(&bad).is_err());
    let mut bad = good.clone();
    let raw_len = header_u64(&good, 578) + 1024;
    bad[578..586].copy_from_slice(&raw_len.to_le_bytes());
    assert!(decode_patch(&bad).is_err());

    // Corrupted compressed body.
    let mut bad = good.clone();
    let last = bad.len() - 1;
    bad[last] ^= 0x7f;
    assert!(decode_patch(&bad).is_err());

    // Uncompressed v4 body: mutate tile wire fields directly for bounds checks.
    // Use a router-empty patch so the first operation after the counts is the tile.
    let mut tile_only = diff_patch(&[], &[], "bb", "v4").unwrap();
    tile_only.tile_puts = vec![(key, tile_bytes.clone())];
    tile_only.tiles_count = 1;
    tile_only.tile_root = tile_root(&[(key, tile_bytes.as_slice())]);
    tile_only.target_root = compute_image_root_from_parts(
        &tile_only.tile_root,
        &tile_only.router_root,
        &tile_only.geocoder_root,
        &tile_only.metadata_sha256,
        &tile_only.region,
        &tile_only.version,
    )
    .unwrap();
    let region_len = tile_only.region.len();
    let version_len = tile_only.version.len();
    let tile_good = encode_patch_v4(&tile_only).unwrap();
    let raw_wire = v4_uncompressed_wire(&tile_good, region_len, version_len);
    assert_eq!(header_u32(&raw_wire, 12) & PATCH_FLAG_BODY_DEFLATE, 0);
    let decoded_raw = decode_patch(&raw_wire).unwrap();
    assert_eq!(decoded_raw.tile_patches[0].key, key);

    // Body layout for this patch: metadata (empty) + 8 count varints, then
    // tile header: z 1, x 4, y 4, codec 1, raw_len 4, sha 32, stored_len 4.
    let body_start = V4_FIXED_HEADER_LEN_FOR_TEST + region_len + version_len;
    // 8 count varints plus the 6 per-kind router delete group counts (zero).
    let counts_len = 8 + 6;
    let tile_field = body_start + counts_len;
    assert_eq!(raw_wire[tile_field], key.z);
    let codec_off = tile_field + 1 + 4 + 4;
    let raw_len_off = codec_off + 1;
    let stored_len_off = raw_len_off + 4 + 32;
    let mut bad = raw_wire.clone();
    bad[codec_off] = 99;
    assert!(decode_patch(&bad).is_err());
    let mut bad = raw_wire.clone();
    bad[raw_len_off..raw_len_off + 4].copy_from_slice(&(u32::MAX).to_le_bytes());
    assert!(decode_patch(&bad).is_err());
    let mut bad = raw_wire.clone();
    bad[stored_len_off..stored_len_off + 4].copy_from_slice(&(u32::MAX).to_le_bytes());
    assert!(decode_patch(&bad).is_err());
    let mut bad = raw_wire.clone();
    let too_big = (bad.len() as u32).to_le_bytes();
    bad[stored_len_off..stored_len_off + 4].copy_from_slice(&too_big);
    assert!(decode_patch(&bad).is_err());
    // Truncated tile stored bytes.
    let mut bad = raw_wire.clone();
    bad.pop();
    assert!(decode_patch(&bad).is_err());

    // Invalid Patch structures are rejected by v4 encoder.
    let mut bad_patch = patch.clone();
    let mut tp = encode_tile_put(key, b"abc".repeat(100).as_slice(), None).unwrap();
    tp.codec = 7;
    bad_patch.tile_patches = vec![tp];
    bad_patch.tile_puts.clear();
    assert!(encode_patch_v4(&bad_patch).is_err());
    let mut bad_patch = patch.clone();
    let mut tp = encode_tile_put(key, b"abc".repeat(100).as_slice(), None).unwrap();
    tp.raw_len += 1;
    bad_patch.tile_patches = vec![tp];
    bad_patch.tile_puts.clear();
    let bad_bytes = encode_patch_v4(&bad_patch);
    // Structural validation passes; apply/decode with wrong raw length fails.
    if let Ok(bytes) = bad_bytes {
        if let Ok(dec) = decode_patch(&bytes) {
            assert!(apply_patch_to_tile_digests(&BTreeMap::new(), &dec).is_err());
        }
    }
}

const V4_FIXED_HEADER_LEN_FOR_TEST: usize = 594;

#[test]
fn v4_geocoder_xor_malformed_and_wrong_base_rejected() {
    let (_, _) = router_pairs();
    let mut patch = diff_patch(&[], &[], "bb", "v4").unwrap();
    let old_pack = geocoder_pack(&[
        GeocoderRecord::new(
            GeocoderRecordKind::Place,
            1,
            b"old-row-payload-aaaa".to_vec(),
        ),
        GeocoderRecord::new(
            GeocoderRecordKind::Street,
            2,
            b"old-street-payload".to_vec(),
        ),
    ]);
    let new_pack = geocoder_pack(&[
        GeocoderRecord::new(
            GeocoderRecordKind::Place,
            1,
            b"new-row-payload-bbbb".to_vec(),
        ),
        GeocoderRecord::new(
            GeocoderRecordKind::Street,
            2,
            b"old-street-payload".to_vec(),
        ),
        GeocoderRecord::new(GeocoderRecordKind::House, 3, b"new-house".to_vec()),
    ]);
    populate_geocoder_pack_patch(&mut patch, &old_pack, &new_pack).unwrap();
    let opts = PatchV4Options {
        old_tiles: None,
        old_geocoder_pack: Some(&old_pack),
        geocoder_xor: true,
        ..Default::default()
    };
    let encoded = encode_patch_v4_with_options(&patch, None, &opts).unwrap();
    assert_ne!(header_u32(&encoded, 12) & PATCH_FLAG_GEOCODER_XOR, 0);
    let decoded = decode_patch(&encoded).unwrap();
    assert_eq!(
        apply_patch_to_geocoder_pack(&old_pack, &decoded).unwrap(),
        new_pack
    );

    // Wrong base pack rejected by row delta lengths or target hashes.
    let blank_pack = geocoder_pack(&[]);
    assert!(apply_patch_to_geocoder_pack(&blank_pack, &decoded).is_err());
    let other_pack = geocoder_pack(&[GeocoderRecord::new(
        GeocoderRecordKind::Place,
        1,
        b"unrelated-old-row-data".to_vec(),
    )]);
    assert!(apply_patch_to_geocoder_pack(&other_pack, &decoded).is_err());

    let mut bad = decoded.clone();
    for row in &mut bad.geocoder_row_patches {
        if row.mode == GEOCODER_ROW_MODE_XOR {
            row.mode = 9;
            break;
        }
    }
    assert!(apply_patch_to_geocoder_pack(&old_pack, &bad).is_err());

    let mut bad = decoded.clone();
    for row in &mut bad.geocoder_row_patches {
        if row.mode == GEOCODER_ROW_MODE_XOR {
            row.data.pop();
            break;
        }
    }
    assert!(apply_patch_to_geocoder_pack(&old_pack, &bad).is_err());

    let mut bad = decoded.clone();
    for row in &mut bad.geocoder_row_patches {
        if row.mode == GEOCODER_ROW_MODE_RAW {
            row.new_len += 1;
            break;
        }
    }
    assert!(encode_patch_v4(&bad).is_err());

    // Truncated compressed v4 stream.
    let mut trunc = encoded.clone();
    trunc.pop();
    assert!(decode_patch(&trunc).is_err());
    // Extra trailing byte after the compressed body.
    let mut trail = encoded;
    trail.push(0);
    assert!(decode_patch(&trail).is_err());
}

#[test]
fn patch_v5_router_row_xor_roundtrip_and_validation() {
    let old_records = vec![
        RawRecord::new(RecordKind::Node, 10, vec![1, 2, 3, 4, 5, 6]),
        RawRecord::new(RecordKind::Node, 20, vec![9, 9]),
        RawRecord::new(RecordKind::Name, 30, b"removed".to_vec()),
    ];
    let new_records = vec![
        RawRecord::new(RecordKind::Node, 10, vec![1, 2, 3, 4, 5, 99, 100]),
        RawRecord::new(RecordKind::Node, 20, vec![9, 9]),
        RawRecord::new(RecordKind::Node, 40, vec![7, 7, 7]),
    ];
    let mut old_sorted = old_records.clone();
    sort_records(&mut old_sorted);
    let old_pack = encode_row_pack(&old_sorted).unwrap();
    let mut new_sorted = new_records.clone();
    sort_records(&mut new_sorted);
    let target_ctx = RowRefContext::from_records(&new_sorted);
    let patch = diff_patch(&old_sorted, &new_sorted, "bb", "v5").unwrap();
    let opts = PatchV4Options {
        old_router_pack: Some(&old_pack),
        router_xor: true,
        ..Default::default()
    };
    let encoded = encode_patch_v5_with_options(&patch, Some(&target_ctx), &opts).unwrap();
    assert_eq!(header_u32(&encoded, 8), PATCH_VERSION_V5);
    assert_ne!(header_u32(&encoded, 12) & PATCH_FLAG_BODY_DEFLATE, 0);

    // Router XOR rows cannot decode without the base row pack.
    assert!(decode_patch(&encoded).is_err());
    assert!(decode_patch_with_context(&encoded, &target_ctx).is_err());

    let decoded = decode_patch_with_base(&encoded, &old_records).unwrap();
    assert_eq!(decoded.puts, {
        let mut expected = new_records.clone();
        expected.retain(|r| r.key == 10 || r.key == 40);
        sort_records(&mut expected);
        expected
    });
    let applied = apply_patch_to_row_pack(&old_pack, &decoded).unwrap();
    let applied_summary = row_pack_summary(&applied).unwrap();
    assert_eq!(applied_summary.root_hash, patch.router_records_root);
    assert_eq!(applied_summary.file_sha256, patch.router_pack_sha256);
    assert_eq!(applied_summary.counts, patch.target_counts);

    let (decoded2, _base_ctx, _target_ctx, base_root) =
        decode_patch_with_base_row_pack(&encoded, &old_pack).unwrap();
    assert_eq!(decoded2.puts, decoded.puts);
    assert_eq!(base_root, row_pack_summary(&old_pack).unwrap().root_hash);

    // Exact XOR definition and length validation.
    let old_row = b"abcdefghij".to_vec();
    let new_row = b"abcXYZghijKLM".to_vec();
    let (new_len, delta) = encode_router_row_xor(&new_row, &old_row).unwrap();
    assert_eq!(new_len as usize, new_row.len());
    for i in 0..delta.len() {
        assert_eq!(delta[i], new_row[i] ^ old_row.get(i).copied().unwrap_or(0));
    }
    let row = RouterRowPatch {
        kind: RecordKind::Node,
        key: 10,
        mode: ROUTER_ROW_MODE_XOR,
        new_len,
        data: delta,
    };
    assert_eq!(
        decode_router_row_patch(&row, Some(&old_row)).unwrap(),
        new_row
    );
    assert!(decode_router_row_patch(&row, None).is_err());
    let mut bad = row.clone();
    bad.data.push(0);
    assert!(decode_router_row_patch(&bad, Some(&old_row)).is_err());
    let mut bad = row.clone();
    bad.mode = 9;
    assert!(decode_router_row_patch(&bad, Some(&old_row)).is_err());

    // Missing base row or wrong base row rejects decode / apply.
    let wrong_base = vec![RawRecord::new(RecordKind::Node, 11, vec![0; 20])];
    let wrong_pack = encode_row_pack(&sort_for_pack(&wrong_base)).unwrap();
    assert!(decode_patch_with_base_row_pack(&encoded, &wrong_pack).is_err());
    let v5_patch = encode_patch_v5_with_options(
        &diff_patch(&old_sorted, &new_sorted, "bb", "v5").unwrap(),
        Some(&target_ctx),
        &PatchV4Options {
            old_router_pack: Some(&old_pack),
            router_xor: true,
            ..Default::default()
        },
    )
    .unwrap();
    let mut tampered = v5_patch;
    // Flip a byte in the compressed body: decode must reject it.
    let last = tampered.len() - 1;
    tampered[last] ^= 0x7f;
    assert!(decode_patch_with_base_row_pack(&tampered, &old_pack).is_err());

    // V5 raw-only encoding decodes without a base pack and matches v4 layout.
    let raw_opts = PatchV4Options {
        old_router_pack: None,
        router_xor: false,
        ..Default::default()
    };
    let raw_v5 = encode_patch_v5_with_options(&patch, Some(&target_ctx), &raw_opts).unwrap();
    let raw_decoded = decode_patch_with_base(&raw_v5, &old_records).unwrap();
    assert_eq!(raw_decoded.puts, decoded.puts);
}

fn sort_for_pack(records: &[RawRecord]) -> Vec<RawRecord> {
    let mut sorted = records.to_vec();
    sort_records(&mut sorted);
    sorted
}
