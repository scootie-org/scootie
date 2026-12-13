//! Durable on-disk odometer cache (`/data/ecu-service/odometer.json`).
//!
//! Stored as `{"version":1,"odometer":<u32>}`. Anything that does not match
//! that exact schema reads as invalid and the caller clears the cached value.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const ODOMETER_FILE_VERSION: u32 = 1;
pub const DEFAULT_ODOMETER_FILE: &str = "/data/ecu-service/odometer.json";

/// Typed error returned by [`Store`] operations.
#[derive(Debug)]
pub enum OdometerError {
    Io {
        op: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    InvalidFormat {
        path: PathBuf,
        detail: String,
    },
    Serialize(serde_json::Error),
}

impl fmt::Display for OdometerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { op, path, source } => write!(f, "{op} {}: {source}", path.display()),
            Self::InvalidFormat { path, detail } => {
                write!(f, "{}: {detail}", path.display())
            }
            Self::Serialize(err) => write!(f, "serialize odometer cache: {err}"),
        }
    }
}

impl std::error::Error for OdometerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Serialize(err) => Some(err),
            Self::InvalidFormat { .. } => None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OdometerRecord {
    version: u32,
    odometer: u32,
}

/// The persistence the service talks to. `FileStore` is the shipped
/// implementation; the harness substitutes one that can be told to fail, because
/// a disk is as much hardware as the NFC reader is.
pub trait Store {
    /// The cached odometer, `None` when there is no valid cache, `Err` when the
    /// cache exists but is unreadable or malformed.
    fn load(&mut self) -> Result<Option<u32>, OdometerError>;
    /// Persist the odometer durably (atomic replace + fsync).
    fn save(&mut self, odometer: u32) -> Result<(), OdometerError>;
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
    fn load(&mut self) -> Result<Option<u32>, OdometerError> {
        match std::fs::read_to_string(&self.path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(OdometerError::Io {
                op: "read",
                path: self.path.clone(),
                source,
            }),
            Ok(text) => parse_odometer(&text, &self.path).map(Some),
        }
    }

    fn save(&mut self, odometer: u32) -> Result<(), OdometerError> {
        let dir = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        std::fs::create_dir_all(&dir).map_err(|source| OdometerError::Io {
            op: "create",
            path: dir.clone(),
            source,
        })?;

        let tmp = dir.join(format!(".odometer-{}", std::process::id()));
        let cleanup = |tmp: &Path| {
            let _ = std::fs::remove_file(tmp);
        };
        let mut body = serde_json::to_string(&OdometerRecord {
            version: ODOMETER_FILE_VERSION,
            odometer,
        })
        .map_err(OdometerError::Serialize)?;
        body.push('\n');
        if let Err(source) = std::fs::write(&tmp, body.as_bytes()) {
            cleanup(&tmp);
            return Err(OdometerError::Io {
                op: "write",
                path: tmp,
                source,
            });
        }
        // fsync the file, then the directory, so a crash cannot leave the rename
        // visible before the bytes it names.
        if let Err(e) = sync_file(&tmp) {
            cleanup(&tmp);
            return Err(e);
        }
        if let Err(source) = std::fs::rename(&tmp, &self.path) {
            cleanup(&tmp);
            return Err(OdometerError::Io {
                op: "rename into",
                path: self.path.clone(),
                source,
            });
        }
        sync_dir(&dir)?;
        Ok(())
    }
}

/// Coalescing background worker wrapping [`FileStore`] so `fsync` never blocks CAN RX.
pub struct AsyncFileStore {
    path: PathBuf,
    shared: std::sync::Arc<(std::sync::Mutex<AsyncState>, std::sync::Condvar)>,
    worker: Option<std::thread::JoinHandle<()>>,
}

struct AsyncState {
    pending: Option<u32>,
    shutdown: bool,
}

impl AsyncFileStore {
    pub fn new(path: impl Into<PathBuf>) -> AsyncFileStore {
        let path = path.into();
        let shared = std::sync::Arc::new((
            std::sync::Mutex::new(AsyncState {
                pending: None,
                shutdown: false,
            }),
            std::sync::Condvar::new(),
        ));
        let worker_shared = std::sync::Arc::clone(&shared);
        let worker_path = path.clone();
        let worker = std::thread::Builder::new()
            .name("ecu-odometer".into())
            .spawn(move || {
                let mut inner = FileStore::new(worker_path);
                let mut retry_backoff = std::time::Duration::from_secs(1);
                loop {
                    let val = {
                        let (lock, cv) = &*worker_shared;
                        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while st.pending.is_none() && !st.shutdown {
                            st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
                        }
                        match st.pending.take() {
                            Some(v) => v,
                            None => return,
                        }
                    };
                    match inner.save(val) {
                        Ok(()) => {
                            retry_backoff = std::time::Duration::from_secs(1);
                        }
                        Err(e) => {
                            log::warn!("odometer persist failed: {e}");
                            let (lock, cv) = &*worker_shared;
                            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                            if st.pending.is_none() {
                                st.pending = Some(val);
                            }
                            if st.shutdown {
                                return;
                            }
                            let _ = cv.wait_timeout(st, retry_backoff);
                            retry_backoff =
                                (retry_backoff * 2).min(std::time::Duration::from_secs(30));
                        }
                    }
                }
            })
            .ok();
        AsyncFileStore {
            path,
            shared,
            worker,
        }
    }
}

impl Store for AsyncFileStore {
    fn load(&mut self) -> Result<Option<u32>, OdometerError> {
        FileStore::new(&self.path).load()
    }

    fn save(&mut self, odometer: u32) -> Result<(), OdometerError> {
        if self.worker.is_none() {
            return FileStore::new(&self.path).save(odometer);
        }
        let (lock, cv) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.pending = Some(odometer);
        cv.notify_one();
        Ok(())
    }
}

impl Drop for AsyncFileStore {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.shared;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.shutdown = true;
            cv.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn sync_file(path: &Path) -> Result<(), OdometerError> {
    let f = std::fs::File::open(path).map_err(|source| OdometerError::Io {
        op: "open",
        path: path.to_path_buf(),
        source,
    })?;
    f.sync_all().map_err(|source| OdometerError::Io {
        op: "sync",
        path: path.to_path_buf(),
        source,
    })
}

fn sync_dir(dir: &Path) -> Result<(), OdometerError> {
    let f = std::fs::File::open(dir).map_err(|source| OdometerError::Io {
        op: "open",
        path: dir.to_path_buf(),
        source,
    })?;
    // Directory fsync is not portable to every platform; a failure to fsync the
    // directory is not a failure to persist the file.
    let _ = f.sync_all();
    Ok(())
}

/// Parse the version-1 JSON odometer cache. Deliberately strict: two known
/// keys, integer values, no unknown fields, no trailing data. A wrong parse
/// clears the odometer rather than inventing one.
fn parse_odometer(text: &str, path: &Path) -> Result<u32, OdometerError> {
    let record: OdometerRecord =
        serde_json::from_str(text).map_err(|err| OdometerError::InvalidFormat {
            path: path.to_path_buf(),
            detail: format!("not a version-1 odometer cache: {err}"),
        })?;
    if record.version != ODOMETER_FILE_VERSION {
        return Err(OdometerError::InvalidFormat {
            path: path.to_path_buf(),
            detail: format!("unsupported odometer cache version {}", record.version),
        });
    }
    Ok(record.odometer)
}
