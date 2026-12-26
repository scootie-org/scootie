//! SQLite MBTiles materialization and row-level tile application.
//!
//! The schema matches the MapLibre `mbtiles://` reader and `compact_mbtiles.py`:
//! `metadata(name, value)` and
//! `tiles(zoom_level, tile_column, tile_row, tile_data)` with a unique
//! `tile_index(zoom_level, tile_column, tile_row)`.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension, Transaction};
use scootie_router_format::tiles::{tile_digest_map, tile_set_root, TileDigestMap, TileKey};

use crate::error::{MapstoreError, Result};

const SCHEMA: &str = "\
CREATE TABLE metadata (name TEXT, value TEXT);
CREATE UNIQUE INDEX metadata_idx ON metadata (name);
CREATE TABLE tiles (
    zoom_level INTEGER,
    tile_column INTEGER,
    tile_row INTEGER,
    tile_data BLOB
);
CREATE UNIQUE INDEX tile_index ON tiles (zoom_level, tile_column, tile_row);
";

/// Convert container metadata JSON into MBTiles `metadata` rows.
///
/// Top-level scalar fields become their plain string value; objects and arrays
/// are stored as compact JSON. Non-object metadata is kept as a single
/// `scootiemap_metadata` row.
pub fn metadata_rows(metadata: &[u8]) -> Vec<(String, Option<String>)> {
    if metadata.is_empty() {
        return Vec::new();
    }
    match serde_json::from_slice::<serde_json::Value>(metadata) {
        Ok(serde_json::Value::Object(map)) => {
            let mut rows = Vec::new();
            for (key, value) in map {
                let text = match value {
                    serde_json::Value::Null => None,
                    serde_json::Value::String(s) => Some(s),
                    serde_json::Value::Number(n) => Some(n.to_string()),
                    serde_json::Value::Bool(b) => Some(b.to_string()),
                    other => serde_json::to_string(&other).ok(),
                };
                rows.push((key, text));
            }
            rows.sort_by(|a, b| a.0.cmp(&b.0));
            rows
        }
        Ok(other) => vec![(
            "scootiemap_metadata".to_string(),
            serde_json::to_string(&other).ok(),
        )],
        Err(_) => vec![(
            "scootiemap_metadata".to_string(),
            Some(String::from_utf8_lossy(metadata).into_owned()),
        )],
    }
}

fn open_fresh(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if path.exists() {
        fs::remove_file(path)?;
    }
    // Remove any stale SQLite sidecars from an interrupted prior attempt.
    for suffix in ["-journal", "-wal", "-shm"] {
        let mut side = path.as_os_str().to_os_string();
        side.push(suffix);
        let _ = fs::remove_file(side);
    }
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA page_size = 4096;
         PRAGMA journal_mode = DELETE;
         PRAGMA synchronous = OFF;
         PRAGMA temp_store = FILE;",
    )?;
    conn.execute_batch(SCHEMA)?;
    Ok(conn)
}

/// Write a fresh MBTiles file from tile payloads and metadata rows.
///
/// Tiles are inserted in sorted `(z, x, y)` order, matching `compact_mbtiles.py`.
pub fn write_mbtiles<'a, I>(
    path: &Path,
    tiles: I,
    metadata: &[(String, Option<String>)],
) -> Result<()>
where
    I: IntoIterator<Item = (TileKey, &'a [u8])>,
{
    let mut rows: Vec<(TileKey, &'a [u8])> = tiles.into_iter().collect();
    rows.sort_by_key(|(key, _)| *key);
    for pair in rows.windows(2) {
        if pair[0].0 == pair[1].0 {
            return Err(MapstoreError::new(format!(
                "duplicate tile key {} in container",
                key_label(pair[0].0)
            )));
        }
    }

    let mut conn = open_fresh(path)?;
    let tx = conn.transaction()?;
    {
        let mut meta =
            tx.prepare("INSERT OR REPLACE INTO metadata (name, value) VALUES (?1, ?2)")?;
        for (name, value) in metadata {
            meta.execute(params![name, value.as_deref()])?;
        }
        let mut insert = tx.prepare(
            "INSERT INTO tiles (zoom_level, tile_column, tile_row, tile_data) VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (key, data) in &rows {
            insert.execute(params![
                i64::from(key.z),
                i64::from(key.x),
                i64::from(key.y),
                *data
            ])?;
        }
    }
    tx.commit()?;
    conn.execute_batch("PRAGMA journal_mode = DELETE;")?;
    drop(conn);
    File::open(path)?.sync_all()?;
    Ok(())
}

/// Copy an active MBTiles file into a staging slot.
pub fn copy_mbtiles(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    if dst.exists() {
        fs::remove_file(dst)?;
    }
    fs::copy(src, dst).map_err(|err| {
        MapstoreError::new(format!(
            "copy mbtiles {} -> {}: {err}",
            src.display(),
            dst.display()
        ))
    })?;
    File::open(dst)?.sync_all()?;
    Ok(())
}

/// Apply tile deletes and upserts to an existing MBTiles file in one transaction.
pub fn apply_tile_changes(
    path: &Path,
    deletes: &[TileKey],
    upserts: &[(TileKey, &[u8])],
) -> Result<()> {
    let mut conn = Connection::open(path)?;
    conn.execute_batch("PRAGMA journal_mode = DELETE; PRAGMA synchronous = FULL;")?;
    let tx = conn.transaction()?;
    {
        let mut delete = tx.prepare(
            "DELETE FROM tiles WHERE zoom_level = ?1 AND tile_column = ?2 AND tile_row = ?3",
        )?;
        for key in deletes {
            delete.execute(params![
                i64::from(key.z),
                i64::from(key.x),
                i64::from(key.y)
            ])?;
        }
        let mut upsert = tx.prepare(
            "INSERT OR REPLACE INTO tiles (zoom_level, tile_column, tile_row, tile_data) \
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (key, data) in upserts {
            upsert.execute(params![
                i64::from(key.z),
                i64::from(key.x),
                i64::from(key.y),
                *data
            ])?;
        }
    }
    tx.commit()?;
    drop(conn);
    File::open(path)?.sync_all()?;
    Ok(())
}

/// Read all tiles from an MBTiles file and return their digest TOC and root.
pub fn verify_tiles(path: &Path) -> Result<(TileDigestMap, [u8; 32], u64)> {
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut stmt = conn.prepare(
        "SELECT zoom_level, tile_column, tile_row, tile_data FROM tiles \
         ORDER BY zoom_level, tile_column, tile_row",
    )?;
    let mut digests = BTreeMap::new();
    let mut bytes_total = 0u64;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let z: i64 = row.get(0)?;
        let x: i64 = row.get(1)?;
        let y: i64 = row.get(2)?;
        let data: Vec<u8> = row.get(3)?;
        if !(0..=255).contains(&z)
            || !(0..=u32::MAX as i64).contains(&x)
            || !(0..=u32::MAX as i64).contains(&y)
        {
            return Err(MapstoreError::new(format!(
                "tile row out of range: z={z} x={x} y={y}"
            )));
        }
        let key = TileKey::new(z as u8, x as u32, y as u32);
        let digest = scootie_router_format::tiles::tile_digest(&data);
        if digests.insert(key, digest).is_some() {
            return Err(MapstoreError::new(format!(
                "duplicate tile key {} in {}",
                key_label(key),
                path.display()
            )));
        }
        bytes_total += data.len() as u64;
    }
    let root = tile_set_root(&digests);
    Ok((digests, root, bytes_total))
}

/// Read digests for only the requested tile keys from an MBTiles file.
/// Missing keys are omitted from the returned map.
pub fn tile_digests_for_keys(path: &Path, keys: &[TileKey]) -> Result<BTreeMap<TileKey, [u8; 32]>> {
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut stmt = conn.prepare(
        "SELECT tile_data FROM tiles WHERE zoom_level = ?1 AND tile_column = ?2 AND tile_row = ?3",
    )?;
    let mut digests = BTreeMap::new();
    for key in keys {
        let data: Option<Vec<u8>> = stmt
            .query_row(
                params![i64::from(key.z), i64::from(key.x), i64::from(key.y)],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(data) = data {
            digests.insert(*key, scootie_router_format::tiles::tile_digest(&data));
        }
    }
    Ok(digests)
}

/// Read all tiles from an MBTiles file into a sorted vector.
pub fn read_tiles(path: &Path) -> Result<Vec<(TileKey, Vec<u8>)>> {
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut stmt = conn.prepare(
        "SELECT zoom_level, tile_column, tile_row, tile_data FROM tiles \
         ORDER BY zoom_level, tile_column, tile_row",
    )?;
    let mut tiles = Vec::new();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let z: i64 = row.get(0)?;
        let x: i64 = row.get(1)?;
        let y: i64 = row.get(2)?;
        let data: Vec<u8> = row.get(3)?;
        if !(0..=255).contains(&z)
            || !(0..=u32::MAX as i64).contains(&x)
            || !(0..=u32::MAX as i64).contains(&y)
        {
            return Err(MapstoreError::new(format!(
                "tile row out of range: z={z} x={x} y={y}"
            )));
        }
        tiles.push((TileKey::new(z as u8, x as u32, y as u32), data));
    }
    Ok(tiles)
}

/// Digest map helper for tests and callers that already hold tile payloads.
pub fn tile_digests<'a>(tiles: impl IntoIterator<Item = (TileKey, &'a [u8])>) -> TileDigestMap {
    tile_digest_map(tiles)
}

pub fn key_label(key: TileKey) -> String {
    format!("{}/{}/{}", key.z, key.x, key.y)
}

/// Drop a transaction-scoped prepared statement helper type for callers.
pub type SqliteTransaction<'a> = Transaction<'a>;

#[cfg(test)]
mod tests {
    use super::*;

    fn key(z: u8, x: u32, y: u32) -> TileKey {
        TileKey::new(z, x, y)
    }

    #[test]
    fn write_apply_and_verify_mbtiles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("map.mbtiles");
        let tiles = vec![
            (key(1, 0, 0), b"a".as_slice()),
            (key(2, 1, 2), b"bb".as_slice()),
        ];
        let meta = vec![
            ("name".to_string(), Some("test".to_string())),
            ("version".to_string(), Some("1".to_string())),
        ];
        write_mbtiles(&path, tiles.clone(), &meta).unwrap();
        let (digests, root, total) = verify_tiles(&path).unwrap();
        assert_eq!(digests.len(), 2);
        assert_eq!(total, 3);
        assert_eq!(root, tile_set_root(&tile_digests(tiles)));
        assert_eq!(
            root,
            tile_set_root(&tile_digests([
                (key(1, 0, 0), b"a".as_slice()),
                (key(2, 1, 2), b"bb".as_slice()),
            ]))
        );

        let conn = Connection::open(&path).unwrap();
        let meta_rows: Vec<(String, Option<String>)> = conn
            .prepare("SELECT name, value FROM metadata ORDER BY name")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(meta_rows, meta);
        conn.close().unwrap();

        apply_tile_changes(
            &path,
            &[key(1, 0, 0)],
            &[(key(2, 1, 2), b"ccc"), (key(3, 4, 5), b"d")],
        )
        .unwrap();
        let (digests, root, _) = verify_tiles(&path).unwrap();
        assert!(!digests.contains_key(&key(1, 0, 0)));
        assert_eq!(digests.len(), 2);
        assert_eq!(
            root,
            tile_set_root(&tile_digests([
                (key(2, 1, 2), b"ccc".as_slice()),
                (key(3, 4, 5), b"d".as_slice()),
            ]))
        );
        let read = read_tiles(&path).unwrap();
        assert_eq!(read[0], (key(2, 1, 2), b"ccc".to_vec()));
        assert_eq!(read[1], (key(3, 4, 5), b"d".to_vec()));
    }

    #[test]
    fn metadata_json_rows_are_plain_and_sorted() {
        let rows = metadata_rows(
            br#"{"version":"2026-03","region":"bb","counts":{"tiles":2},"nullable":null}"#,
        );
        assert_eq!(
            rows,
            vec![
                ("counts".to_string(), Some("{\"tiles\":2}".to_string())),
                ("nullable".to_string(), None),
                ("region".to_string(), Some("bb".to_string())),
                ("version".to_string(), Some("2026-03".to_string())),
            ]
        );
    }
}
