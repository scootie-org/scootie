//! Durable on-disk odometer cache (`/data/ecu-service/odometer.json`).
//!
//! Stored as `{"version":1,"odometer":<u32>}`. Anything that does not match
//! that exact schema reads as invalid and the caller clears the cached value.

use std::path::{Path, PathBuf};

pub const ODOMETER_FILE_VERSION: u32 = 1;
pub const DEFAULT_ODOMETER_FILE: &str = "/data/ecu-service/odometer.json";

/// The persistence the service talks to. `FileStore` is the shipped
/// implementation; the harness substitutes one that can be told to fail, because
/// a disk is as much hardware as the NFC reader is.
pub trait Store {
    /// The cached odometer, `None` when there is no valid cache, `Err` when the
    /// cache exists but is unreadable or malformed.
    fn load(&mut self) -> Result<Option<u32>, String>;
    /// Persist the odometer durably (atomic replace + fsync).
    fn save(&mut self, odometer: u32) -> Result<(), String>;
}

pub struct FileStore {
    path: PathBuf,
}

impl FileStore {
    pub fn new(path: impl Into<PathBuf>) -> FileStore {
        FileStore { path: path.into() }
    }
}

impl Store for FileStore {
    fn load(&mut self) -> Result<Option<u32>, String> {
        match std::fs::read_to_string(&self.path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("read {}: {e}", self.path.display())),
            Ok(text) => parse_odometer(&text)
                .map(Some)
                .ok_or_else(|| format!("{}: not a version-1 odometer cache", self.path.display())),
        }
    }

    fn save(&mut self, odometer: u32) -> Result<(), String> {
        let dir = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;

        let tmp = dir.join(format!(".odometer-{}", std::process::id()));
        let cleanup = |tmp: &Path| {
            let _ = std::fs::remove_file(tmp);
        };
        let body = format!("{{\"version\":{ODOMETER_FILE_VERSION},\"odometer\":{odometer}}}\n");
        if let Err(e) = std::fs::write(&tmp, body.as_bytes()) {
            cleanup(&tmp);
            return Err(format!("write {}: {e}", tmp.display()));
        }
        // fsync the file, then the directory, so a crash cannot leave the rename
        // visible before the bytes it names (`odometer_cache.go:420-455`).
        if let Err(e) = sync_file(&tmp) {
            cleanup(&tmp);
            return Err(e);
        }
        if let Err(e) = std::fs::rename(&tmp, &self.path) {
            cleanup(&tmp);
            return Err(format!("rename into {}: {e}", self.path.display()));
        }
        sync_dir(&dir)?;
        Ok(())
    }
}

fn sync_file(path: &Path) -> Result<(), String> {
    let f = std::fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    f.sync_all().map_err(|e| format!("sync {}: {e}", path.display()))
}

fn sync_dir(dir: &Path) -> Result<(), String> {
    let f = std::fs::File::open(dir).map_err(|e| format!("open {}: {e}", dir.display()))?;
    // Directory fsync is not portable to every platform; a failure to fsync the
    // directory is not a failure to persist the file.
    let _ = f.sync_all();
    Ok(())
}

/// Parse the version-1 JSON odometer cache. Deliberately strict: two known
/// keys, integer values, no trailing data. A wrong parse clears the odometer
/// rather than inventing one.
fn parse_odometer(text: &str) -> Option<u32> {
    let body = text.trim();
    let body = body.strip_prefix('{')?.strip_suffix('}')?;
    let mut version: Option<u32> = None;
    let mut odometer: Option<u32> = None;
    for part in body.split(',') {
        let (key, value) = part.split_once(':')?;
        let key = key.trim().trim_matches('"');
        let value = value.trim();
        match key {
            "version" => version = Some(value.parse().ok()?),
            "odometer" => odometer = Some(value.parse().ok()?),
            // An unknown field is a shape we do not understand (Go's
            // DisallowUnknownFields): treat the whole cache as invalid.
            _ => return None,
        }
    }
    if version? != ODOMETER_FILE_VERSION {
        return None;
    }
    odometer
}
