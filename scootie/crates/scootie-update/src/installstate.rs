//! The durable install record: which release was installed, which booted, and
//! whether that install is still owed a verdict.
//!
//! SWUpdate is a one-shot installer — it writes the inactive slot and exits —
//! so the update service is the only thing that remembers the A/B trial. This
//! record replaces the deleted Mender status store, and it is written **before**
//! the boot environment is flipped, so a power cut between the two leaves a
//! pending record the next boot refuses to ignore (fail closed, never a silent
//! re-install).
//!
//! Two roots stay disjoint: this record and the commit gate live
//! under `/data/ota/`; nothing is written into an image's read-only root.

use std::fmt;
use std::fs;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::device::{UpdateObservation, UpdatePhase};

/// Typed error returned by [`Store`] install-state operations.
#[derive(Debug)]
pub enum InstallStateError {
    Read {
        path: PathBuf,
        source: io::Error,
    },
    Decode {
        path: PathBuf,
        source: serde_json::Error,
    },
    Encode(serde_json::Error),
    Write {
        path: PathBuf,
        source: io::Error,
    },
    NoArmedRecord(PathBuf),
    NoRecordToCommit(PathBuf),
    NoPendingInstall(PathBuf),
}

impl fmt::Display for InstallStateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InstallStateError::Read { path, source } => {
                write!(f, "read {}: {source}", path.display())
            }
            InstallStateError::Decode { path, source } => {
                write!(f, "decode {}: {source}", path.display())
            }
            InstallStateError::Encode(source) => write!(f, "encode install record: {source}"),
            InstallStateError::Write { path, source } => {
                write!(f, "write {}: {source}", path.display())
            }
            InstallStateError::NoArmedRecord(path) => {
                write!(f, "{} has no armed record to complete", path.display())
            }
            InstallStateError::NoRecordToCommit(path) => {
                write!(f, "{} has no record to commit", path.display())
            }
            InstallStateError::NoPendingInstall(path) => {
                write!(f, "{} has no pending install to commit", path.display())
            }
        }
    }
}

impl std::error::Error for InstallStateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            InstallStateError::Read { source, .. } | InstallStateError::Write { source, .. } => {
                Some(source)
            }
            InstallStateError::Decode { source, .. } | InstallStateError::Encode(source) => {
                Some(source)
            }
            InstallStateError::NoArmedRecord(_)
            | InstallStateError::NoRecordToCommit(_)
            | InstallStateError::NoPendingInstall(_) => None,
        }
    }
}

impl From<InstallStateError> for String {
    fn from(err: InstallStateError) -> Self {
        err.to_string()
    }
}

/// The OTA-owned state root.
pub const STATE_DIR: &str = "/data/ota";

/// The record's default path for one component.
pub fn default_path(component: &str) -> PathBuf {
    PathBuf::from(format!("{STATE_DIR}/install-state-{component}.json"))
}

/// One component's install identity.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Record {
    /// The artifact the last verified commit landed on.
    pub committed_artifact: String,
    pub committed_version: String,
    /// The artifact installed and awaiting its verdict.
    pub pending_artifact: String,
    pub pending_version: String,
    /// The install started and has not reported: refuse, never re-install.
    pub armed: bool,
}

/// The record's durable store. A missing file is the empty state; a corrupt one
/// is an honest error, never a default.
#[derive(Clone, Debug)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn new(component: &str) -> Store {
        Store {
            path: default_path(component),
        }
    }

    pub fn at(path: impl Into<PathBuf>) -> Store {
        Store { path: path.into() }
    }

    pub fn load(&self) -> Result<Option<Record>, InstallStateError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(InstallStateError::Read {
                    path: self.path.clone(),
                    source,
                });
            }
        };
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|source| InstallStateError::Decode {
                path: self.path.clone(),
                source,
            })
    }

    pub fn save(&self, record: &Record) -> Result<(), InstallStateError> {
        let bytes = serde_json::to_vec_pretty(record).map_err(InstallStateError::Encode)?;
        crate::atomic_file::write(&self.path, &bytes).map_err(|source| InstallStateError::Write {
            path: self.path.clone(),
            source,
        })
    }

    /// Record an install as started, **before** SWUpdate runs: a crash from here
    /// on leaves an armed record that the next boot refuses to install over.
    ///
    /// When the store is settled (`!armed && pending_artifact.is_empty()`),
    /// `committed_version` is seeded or refreshed from `running_version` so
    /// first-OTA recovery and rollback after an out-of-band slot switch always
    /// know the true baseline slot.
    pub fn arm(
        &self,
        artifact: &str,
        version: &str,
        running_version: &str,
    ) -> Result<(), InstallStateError> {
        let mut record = self.load()?.unwrap_or_default();
        let running = running_version.trim();
        if !running.is_empty() && !record.armed && record.pending_artifact.is_empty() {
            if record.committed_version.is_empty() {
                record.committed_version = running.to_string();
            } else if !crate::device::same_version(&record.committed_version, running) {
                record.committed_version = running.to_string();
                record.committed_artifact.clear();
            }
        }
        record.pending_artifact = artifact.to_string();
        record.pending_version = version.to_string();
        record.armed = true;
        self.save(&record)
    }

    /// The install exited 0: the pending identity is now the trial boot's.
    pub fn complete(&self) -> Result<(), InstallStateError> {
        let mut record = self
            .load()?
            .ok_or_else(|| InstallStateError::NoArmedRecord(self.path.clone()))?;
        record.armed = false;
        self.save(&record)
    }

    /// The install failed or was abandoned: forget the pending identity, keep
    /// the committed one.
    pub fn abort(&self) -> Result<(), InstallStateError> {
        let mut record = self.load()?.unwrap_or_default();
        record.pending_artifact.clear();
        record.pending_version.clear();
        record.armed = false;
        self.save(&record)
    }

    /// The commit gate accepted the trial boot: the pending identity becomes the
    /// committed one.
    pub fn commit(&self) -> Result<(), InstallStateError> {
        let mut record = self
            .load()?
            .ok_or_else(|| InstallStateError::NoRecordToCommit(self.path.clone()))?;
        if record.pending_artifact.is_empty() {
            return Err(InstallStateError::NoPendingInstall(self.path.clone()));
        }
        record.committed_artifact = std::mem::take(&mut record.pending_artifact);
        record.committed_version = std::mem::take(&mut record.pending_version);
        record.armed = false;
        self.save(&record)
    }
}

/// Project a record into the seam's observation. An armed record is
/// `Inconsistent`: an install was interrupted and nothing may proceed as if it
/// had never happened.
pub fn observation(record: Option<&Record>) -> UpdateObservation {
    let record = record.cloned().unwrap_or_default();
    let phase = if record.armed {
        UpdatePhase::Inconsistent
    } else if record.pending_artifact.is_empty() {
        UpdatePhase::NoUpdate
    } else {
        UpdatePhase::NeedsCommit
    };
    UpdateObservation {
        phase,
        committed_artifact: record.committed_artifact,
        committed_version: record.committed_version,
        pending_artifact: record.pending_artifact,
        pending_version: record.pending_version,
    }
}

#[cfg(test)]
#[path = "../tests/unit/installstate.rs"]
mod tests;
