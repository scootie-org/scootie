use std::collections::BTreeMap;

use scootie_router_format::*;

type Tiles = BTreeMap<TileKey, Vec<u8>>;

fn tiles(entries: &[(TileKey, &[u8])]) -> Tiles {
    entries
        .iter()
        .map(|(key, data)| (*key, data.to_vec()))
        .collect()
}

fn digests(tiles: &Tiles) -> TileDigestMap {
    tile_digest_map(tiles.iter().map(|(key, data)| (*key, data.as_slice())))
}

fn encode(old: &Tiles, new: &Tiles) -> EncodedTileDelta {
    let old_digests = digests(old);
    let new_digests = digests(new);
    encode_tile_delta(
        &old_digests,
        &new_digests,
        |key| {
            old.get(&key)
                .map(Vec::as_slice)
                .ok_or_else(|| FormatError::new("missing old tile"))
        },
        |key| {
            new.get(&key)
                .map(Vec::as_slice)
                .ok_or_else(|| FormatError::new("missing new tile"))
        },
    )
    .unwrap()
}

fn apply_to_tiles(delta: &[u8], old: &Tiles) -> Result<(Tiles, TileApplyReport), FormatError> {
    let old_digests = digests(old);
    let mut out = old.clone();
    let mut removed_keys = Vec::new();
    let report = apply_tile_delta(
        delta,
        &old_digests,
        |key| Ok::<_, FormatError>(old.get(&key).map(Vec::as_slice)),
        |key, bytes| {
            out.insert(key, bytes.to_vec());
            Ok(())
        },
        |key| {
            removed_keys.push(key);
            Ok(())
        },
    )?;
    for key in removed_keys {
        out.remove(&key);
    }
    Ok((out, report))
}

fn sample_old() -> Tiles {
    tiles(&[
        (TileKey::new(6, 10, 20), b"unchanged tile payload"),
        (
            TileKey::new(8, 100, 200),
            b"old road tile with many repeated street name bytes old road",
        ),
        (TileKey::new(8, 101, 200), b"tile that will be deleted"),
        (TileKey::new(9, 300, 400), b"old water tile"),
    ])
}

fn sample_new() -> Tiles {
    tiles(&[
        (TileKey::new(6, 10, 20), b"unchanged tile payload"),
        (
            TileKey::new(8, 100, 200),
            b"new road tile with many repeated street name bytes new road",
        ),
        (TileKey::new(9, 300, 400), b"new water tile"),
        (TileKey::new(11, 500, 600), b"added tile payload"),
    ])
}

#[test]
fn toc_diff_and_root_only_report_changed_keys() {
    let old = sample_old();
    let new = sample_new();
    let old_digests = digests(&old);
    let new_digests = digests(&new);

    let old_root = tile_set_root(&old_digests);
    let new_root = tile_set_root(&new_digests);
    assert_ne!(old_root, new_root);
    assert_eq!(old_root, tile_set_root(&digests(&old)));
    assert_eq!(tile_digest(b"abc"), tile_digest(b"abc"));

    let diff = diff_tile_catalogs(&old_digests, &new_digests);
    assert_eq!(
        diff.changed,
        vec![TileKey::new(8, 100, 200), TileKey::new(9, 300, 400)]
    );
    assert_eq!(diff.added, vec![TileKey::new(11, 500, 600)]);
    assert_eq!(diff.removed, vec![TileKey::new(8, 101, 200)]);
    assert_eq!(diff.unchanged, 1);
    assert_eq!(
        diff.changed_or_added().collect::<Vec<_>>(),
        vec![
            TileKey::new(8, 100, 200),
            TileKey::new(9, 300, 400),
            TileKey::new(11, 500, 600),
        ]
    );

    // Comparing any two installed/target TOCs works in either direction.
    let reverse = diff_tile_catalogs(&new_digests, &old_digests);
    assert_eq!(reverse.changed, diff.changed);
    assert_eq!(reverse.added, diff.removed);
    assert_eq!(reverse.removed, diff.added);
    assert_eq!(reverse.unchanged, 1);
}

#[test]
fn delta_roundtrips_forward_and_backward_without_touching_unchanged_tiles() {
    let old = sample_old();
    let new = sample_new();
    let encoded = encode(&old, &new);
    assert_eq!(encoded.ops, 4);
    assert_eq!(encoded.changed, 2);
    assert_eq!(encoded.added, 1);
    assert_eq!(encoded.removed, 1);
    assert_eq!(encoded.source_root, tile_set_root(&digests(&old)));
    assert_eq!(encoded.target_root, tile_set_root(&digests(&new)));

    let (applied, report) = apply_to_tiles(&encoded.bytes, &old).unwrap();
    assert_eq!(applied, new);
    assert_eq!(report.ops, 4);
    assert_eq!(report.changed, 2);
    assert_eq!(report.added, 1);
    assert_eq!(report.removed, 1);
    assert_eq!(report.source_root, encoded.source_root);
    assert_eq!(report.target_root, encoded.target_root);

    // Backward delta uses the new bytes as dictionary and reproduces old exactly.
    let backward = encode(&new, &old);
    let (restored, reverse_report) = apply_to_tiles(&backward.bytes, &new).unwrap();
    assert_eq!(restored, old);
    assert_eq!(reverse_report.changed, 2);
    assert_eq!(reverse_report.added, 1);
    assert_eq!(reverse_report.removed, 1);

    // Tracing callbacks confirms unchanged tiles are never fetched or written.
    let old_digests = digests(&old);
    let mut out = old.clone();
    let mut fetched = Vec::new();
    let mut written = Vec::new();
    let mut removed = Vec::new();
    apply_tile_delta(
        &encoded.bytes,
        &old_digests,
        |key| {
            fetched.push(key);
            Ok::<_, FormatError>(old.get(&key).map(Vec::as_slice))
        },
        |key, bytes| {
            written.push(key);
            out.insert(key, bytes.to_vec());
            Ok(())
        },
        |key| {
            removed.push(key);
            Ok(())
        },
    )
    .unwrap();
    for key in &removed {
        out.remove(key);
    }
    assert_eq!(out, new);
    assert!(!fetched.contains(&TileKey::new(6, 10, 20)));
    assert!(!written.contains(&TileKey::new(6, 10, 20)));
    assert_eq!(
        written,
        vec![
            TileKey::new(8, 100, 200),
            TileKey::new(9, 300, 400),
            TileKey::new(11, 500, 600)
        ]
    );
    assert_eq!(removed, vec![TileKey::new(8, 101, 200)]);
}

#[test]
fn encoding_is_deterministic_and_unchanged_only_delta_is_header_only() {
    let old = sample_old();
    let new = sample_new();
    let first = encode(&old, &new);
    let second = encode(&old, &new);
    assert_eq!(first.bytes, second.bytes);

    let same = encode(&old, &old);
    assert_eq!(same.ops, 0);
    assert_eq!(same.bytes.len(), 81);
    let (applied, report) = apply_to_tiles(&same.bytes, &old).unwrap();
    assert_eq!(applied, old);
    assert_eq!(report.ops, 0);
}

#[test]
fn corrupt_truncated_and_mismatched_deltas_are_rejected() {
    let old = sample_old();
    let new = sample_new();
    let encoded = encode(&old, &new);
    let delta = encoded.bytes.clone();

    // Truncations at header and payload boundaries.
    assert!(apply_to_tiles(&delta[..40], &old).is_err());
    assert!(apply_to_tiles(&delta[..delta.len() - 1], &old).is_err());
    assert!(apply_to_tiles(&[], &old).is_err());

    // Bad magic/version/codec.
    let mut bad = delta.clone();
    bad[0] = b'X';
    assert!(apply_to_tiles(&bad, &old).is_err());
    let mut bad = delta.clone();
    bad[8..12].copy_from_slice(&2u32.to_le_bytes());
    assert!(apply_to_tiles(&bad, &old).is_err());
    let mut bad = delta.clone();
    bad[12] = 99;
    assert!(apply_to_tiles(&bad, &old).is_err());

    // Trailing bytes rejected.
    let mut bad = delta.clone();
    bad.push(0);
    assert!(apply_to_tiles(&bad, &old).is_err());

    // Wrong source TOC fails the source root check.
    let other_source = tiles(&[(TileKey::new(6, 10, 20), b"different")]);
    assert!(apply_to_tiles(&delta, &other_source).is_err());

    // Corrupt target root in header.
    let mut bad = delta.clone();
    let target_root_offset = 8 + 4 + 1 + 4 + 32;
    bad[target_root_offset] ^= 0xff;
    assert!(apply_to_tiles(&bad, &old).is_err());

    // Corrupt first operation's new hash (first op at offset 81: tag, key, hash).
    let mut bad = delta.clone();
    let first_hash_offset = 81 + 1 + 9;
    bad[first_hash_offset] ^= 0xff;
    assert!(apply_to_tiles(&bad, &old).is_err());

    // Corrupt compressed bytes of first op.
    let mut bad = delta.clone();
    let first_compressed_offset = 81 + 1 + 9 + 32 + 4 + 4;
    bad[first_compressed_offset] ^= 0xff;
    assert!(apply_to_tiles(&bad, &old).is_err());

    // Huge declared uncompressed length is rejected before decompression.
    let mut bad = delta.clone();
    let first_len_offset = 81 + 1 + 9 + 32;
    bad[first_len_offset..first_len_offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(apply_to_tiles(&bad, &old).is_err());

    // Op count mismatch leaves trailing bytes.
    let mut bad = delta.clone();
    bad[13..17].copy_from_slice(&0u32.to_le_bytes());
    assert!(apply_to_tiles(&bad, &old).is_err());

    // Callback-provided old bytes that do not match the source TOC are rejected.
    let old_digests = digests(&old);
    let result = apply_tile_delta(
        &delta,
        &old_digests,
        |_| Ok::<_, FormatError>(Some(&b"wrong old bytes"[..])),
        |_, _| Ok(()),
        |_| Ok(()),
    );
    assert!(result.is_err());

    // Missing old bytes for a changed tile are rejected.
    let result = apply_tile_delta(
        &delta,
        &old_digests,
        |_| Ok::<_, FormatError>(None::<&[u8]>),
        |_, _| Ok(()),
        |_| Ok(()),
    );
    assert!(result.is_err());
}
