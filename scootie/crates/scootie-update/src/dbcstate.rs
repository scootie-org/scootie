//! The DBC activation-attempt store.
//!
//! The dashboard computer (DBC) is updated by an MDB-driven install and then
//! activated by a reboot. Between "artifact installed" and "commit verified" the
//! MDB must remember **which** artifact it asked the DBC to boot into and
//! **which boot** the request belonged to, so the next boot can tell "the reboot
//! never happened" (same boot ID) from "we came back on the committed rootfs"
//! (different boot ID). That record is a single JSON file:
//!
//! ```json
//! {"artifact":"scootie-dbc-1.2.3.swu","boot_id":"9f2c…"}
//! ```
//!
//! This module is the sole owner of that file's path, schema and atomic write
//! sequence. It is a leaf: it imports nothing from [`crate::service`], so the
//! install tail and the gate rollback can call it without either
//! caller knowing how the record is stored.
//!
//! Durability uses a temp file in the same directory, `fsync` on the file,
//! `rename` over the target, and `fsync` on the directory so a power loss can
//! never expose a half-written document. [`load`] distinguishes "no record"
//! ([`None`]) from a real I/O or JSON error.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The activation attempt for one DBC artifact (`artifact`, `boot_id`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ActivationAttempt {
    pub artifact: String,
    pub boot_id: String,
}

impl ActivationAttempt {
    pub fn new(artifact: impl Into<String>, boot_id: impl Into<String>) -> ActivationAttempt {
        ActivationAttempt {
            artifact: artifact.into(),
            boot_id: boot_id.into(),
        }
    }

    fn is_complete(&self) -> bool {
        !self.artifact.is_empty() && !self.boot_id.is_empty()
    }
}

/// A store failure. "No record" is not an error; see [`load`].
#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// The file exists but is not the JSON document this store wrote.
    Decode(serde_json::Error),
    /// The file decoded, but `artifact` or `boot_id` is absent/empty.
    Incomplete,
    /// [`save`] refused an attempt with no artifact or no boot ID.
    RefusedIncomplete,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "DBC activation attempt I/O: {e}"),
            Error::Decode(e) => write!(f, "decode DBC activation attempt: {e}"),
            Error::Incomplete => write!(f, "incomplete DBC activation attempt"),
            Error::RefusedIncomplete => {
                write!(f, "refusing to save an incomplete activation attempt")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            Error::Decode(e) => Some(e),
            Error::Incomplete | Error::RefusedIncomplete => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Error {
        Error::Io(e)
    }
}

/// Where the record lives. The store is DBC-only; the component parameter keeps
/// that explicit at every call site instead of hiding a constant.
pub fn default_path(component: &str) -> PathBuf {
    PathBuf::from(format!("/data/ota/{component}-activation-attempt"))
}

/// Read the record. A missing file is `Ok(None)`; a corrupt or incomplete file
/// is an error, never a silent empty record.
pub fn load(path: &Path) -> Result<Option<ActivationAttempt>, Error> {
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::Io(e)),
    };
    let value: serde_json::Value = serde_json::from_slice(&data).map_err(Error::Decode)?;
    if !value.is_object() {
        return Err(Error::Incomplete);
    }
    let attempt: ActivationAttempt =
        serde_json::from_value(value).map_err(|_| Error::Incomplete)?;
    if !attempt.is_complete() {
        return Err(Error::Incomplete);
    }
    Ok(Some(attempt))
}

/// Atomically replace the record, creating the parent directory. Refuses an
/// attempt missing either field: the next boot cannot decide anything from it.
pub fn save(path: &Path, attempt: &ActivationAttempt) -> Result<(), Error> {
    if !attempt.is_complete() {
        return Err(Error::RefusedIncomplete);
    }
    let data = serde_json::to_vec(attempt).map_err(Error::Decode)?;
    crate::atomic_file::write(path, &data)?;
    Ok(())
}

/// Remove the record. A missing file is success, so callers can clear
/// unconditionally.
pub fn clear(path: &Path) -> Result<(), Error> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::Io(e)),
    }
}

#[cfg(test)]
#[path = "../tests/unit/dbcstate.rs"]
mod tests;
