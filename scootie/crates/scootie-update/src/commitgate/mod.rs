//! Persistence for the commit gate's decision state (`internal/commitgate`).
//!
//! The gate decides whether a pending staged `.swu` — already written into the
//! inactive slot and booted as the trial — is committed or rolled back, and both
//! outcomes outlive the process: the service restarts, and a rollback is only
//! landed by the bootloader on the next boot (rewriting `mender_boot_part` back
//! to the committed slot). Two documents are kept, with different lifetimes:
//!
//! - the **marker**, one per attempt: which artifact is waiting, which boot the
//!   window is in, how long the gate has evaluated it, and whether a rollback
//!   was already attempted. A restart or a reboot resumes it;
//! - the **quarantine**, one list per component: artifacts a rollback already
//!   rejected, so the next startup does not reinstall the image the gate just
//!   discarded.
//!
//! Both are written atomically (temp file, `fsync`, `rename`, directory
//! `fsync`), so a power loss cannot expose a partial document. A missing file
//! is the empty state; a corrupt one is an honest error, never a default.
//!
//! Timestamps are milliseconds on the service's own clock (the harness virtual
//! clock; the monotonic clock on target). `first_seen` is never rewritten and
//! `waiting` is what the deadline is measured against, so powered-off time does
//! not count against an update.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The marker verdicts a *kept* marker can carry. A marker whose decision has
/// been carried out is removed, and the verdict itself is published in the
/// `ota` hash.
pub const VERDICT_WAITING: &str = "waiting";
pub const VERDICT_ROLLED_BACK: &str = "rolled-back";

/// Default marker path, one per component (`DefaultMarkerPath`).
pub fn default_marker_path(component: &str) -> PathBuf {
    PathBuf::from(format!("/data/ota/commit-gate-{component}.json"))
}

/// Default quarantine path, one per component (`DefaultQuarantinePath`).
pub fn default_quarantine_path(component: &str) -> PathBuf {
    PathBuf::from(format!("/data/ota/commit-gate-quarantine-{component}.json"))
}

fn default_boot_attempts() -> u32 {
    1
}

/// One gated commit attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Marker {
    /// The pending artifact the window is about.
    pub artifact: String,
    pub pending_version: String,
    /// The kernel boot ID the window is running in. A window can span boots.
    pub boot_id: String,
    /// Number of trial boots observed for this attempt (starts at 1).
    #[serde(default = "default_boot_attempts")]
    pub boot_attempts: u32,
    /// When the attempt began waiting. Never rewritten.
    #[serde(rename = "first_seen")]
    pub first_seen_ms: u64,
    /// How long the gate has evaluated this attempt with the component up.
    #[serde(rename = "waiting")]
    pub waiting_ms: u64,
    /// Set *before* asking the transport to roll back (repoint
    /// `mender_boot_part` at the committed slot): on the next boot it separates
    /// "the rollback did not land" from a fresh attempt.
    pub rollback_attempted: bool,
    /// The last observed state of each probe, by stable name.
    pub probes: std::collections::BTreeMap<String, bool>,
    /// The last decision, kept for post-mortem while the marker is live.
    pub verdict: String,
    pub reason: String,
    #[serde(rename = "updated_at")]
    pub updated_at_ms: u64,
}

impl Default for Marker {
    fn default() -> Self {
        Marker {
            artifact: String::new(),
            pending_version: String::new(),
            boot_id: String::new(),
            boot_attempts: default_boot_attempts(),
            first_seen_ms: 0,
            waiting_ms: 0,
            rollback_attempted: false,
            probes: std::collections::BTreeMap::new(),
            verdict: String::new(),
            reason: String::new(),
            updated_at_ms: 0,
        }
    }
}

impl Marker {
    fn is_complete(&self) -> bool {
        !self.artifact.is_empty() && !self.boot_id.is_empty()
    }
}

/// A store failure. A missing document is not an error; see [`Store::load`].
#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// The file exists but is not the document this store wrote.
    Decode(serde_json::Error),
    /// The marker decoded, but `artifact` or `boot_id` is absent/empty.
    Incomplete,
    /// A write was refused because it would store an unusable marker.
    RefusedIncomplete,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "commit gate store I/O: {e}"),
            Error::Decode(e) => write!(f, "decode commit gate document: {e}"),
            Error::Incomplete => write!(f, "commit gate marker is incomplete"),
            Error::RefusedIncomplete => {
                write!(f, "refusing to save an incomplete commit gate marker")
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

/// The marker and quarantine for one component.
#[derive(Clone, Debug)]
pub struct Store {
    marker_path: PathBuf,
    quarantine_path: PathBuf,
}

impl Store {
    /// The store a component keeps under `/data/ota/`.
    pub fn new(component: &str) -> Store {
        Store {
            marker_path: default_marker_path(component),
            quarantine_path: default_quarantine_path(component),
        }
    }

    /// A store at explicit paths, for tests and the harness.
    pub fn at(marker_path: impl Into<PathBuf>, quarantine_path: impl Into<PathBuf>) -> Store {
        Store {
            marker_path: marker_path.into(),
            quarantine_path: quarantine_path.into(),
        }
    }

    pub fn marker_path(&self) -> &Path {
        &self.marker_path
    }

    pub fn quarantine_path(&self) -> &Path {
        &self.quarantine_path
    }

    /// The marker, or `None` when there is none (the normal state for a device
    /// that owes no commit).
    pub fn load(&self) -> Result<Option<Marker>, Error> {
        let data = match fs::read(&self.marker_path) {
            Ok(data) => data,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::Io(e)),
        };
        marker_from_json(&data).map(Some)
    }

    /// Atomically replace the marker.
    pub fn save(&self, marker: &Marker) -> Result<(), Error> {
        if !marker.is_complete() {
            return Err(Error::RefusedIncomplete);
        }
        write_atomic(
            &self.marker_path,
            &serde_json::to_value(marker).map_err(Error::Decode)?,
        )
    }

    /// Remove the marker. A carried-out decision has no further use: the next
    /// boot either owes nothing or opens a fresh attempt.
    pub fn clear(&self) -> Result<(), Error> {
        remove_if_present(&self.marker_path)
    }

    /// The quarantined artifact names.
    pub fn list(&self) -> Result<Vec<String>, Error> {
        let data = match fs::read(&self.quarantine_path) {
            Ok(data) => data,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(Error::Io(e)),
        };
        let value: Value = serde_json::from_slice(&data).map_err(Error::Decode)?;
        let list = value
            .get("artifacts")
            .and_then(Value::as_array)
            .ok_or(Error::Incomplete)?;
        Ok(list
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect())
    }

    pub fn quarantined(&self, artifact: &str) -> Result<bool, Error> {
        Ok(self.list()?.iter().any(|entry| entry == artifact))
    }

    /// Record `artifact` as rejected. Adding an artifact already listed is a
    /// no-op.
    pub fn add_quarantine(&self, artifact: &str) -> Result<(), Error> {
        if artifact.is_empty() {
            return Err(Error::RefusedIncomplete);
        }
        let mut list = self.list()?;
        if list.iter().any(|entry| entry == artifact) {
            return Ok(());
        }
        list.push(artifact.to_string());
        self.write_quarantine(&list)
    }

    /// Drop entries for which `keep` returns false. The caller passes a
    /// predicate over the running version: an entry at or below it can never
    /// become an install target again.
    pub fn prune_quarantine(&self, keep: impl Fn(&str) -> bool) -> Result<(), Error> {
        let list = self.list()?;
        let kept: Vec<String> = list.iter().filter(|e| keep(e)).cloned().collect();
        if kept.len() == list.len() {
            return Ok(());
        }
        if kept.is_empty() {
            return remove_if_present(&self.quarantine_path);
        }
        self.write_quarantine(&kept)
    }

    fn write_quarantine(&self, list: &[String]) -> Result<(), Error> {
        let mut obj = Map::new();
        obj.insert(
            "artifacts".to_string(),
            Value::Array(list.iter().map(|a| Value::String(a.clone())).collect()),
        );
        write_atomic(&self.quarantine_path, &Value::Object(obj))
    }
}

fn remove_if_present(path: &Path) -> Result<(), Error> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::Io(e)),
    }
}

fn marker_from_json(data: &[u8]) -> Result<Marker, Error> {
    let value: Value = serde_json::from_slice(data).map_err(Error::Decode)?;
    if !value.is_object() {
        return Err(Error::Incomplete);
    }
    let marker: Marker = serde_json::from_value(value).map_err(Error::Decode)?;
    if !marker.is_complete() {
        return Err(Error::Incomplete);
    }
    Ok(marker)
}

/// Replace `path` through a temporary file in the same directory, followed by a
/// directory sync, so a power loss cannot expose a partial document.
fn write_atomic(path: &Path, value: &Value) -> Result<(), Error> {
    let mut data = serde_json::to_vec_pretty(value).map_err(Error::Decode)?;
    data.push(b'\n');
    crate::atomic_file::write(path, &data)?;
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/commitgate/mod.rs"]
mod tests;
