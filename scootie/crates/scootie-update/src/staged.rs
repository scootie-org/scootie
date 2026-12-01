//! `apply-staged-updates` — staged local-update discovery and selection.
//!
//! The installer (or an operator over SSH) copies a `.swu` into the component's
//! download dir and queues the **path-free** command `apply-staged-updates`.
//! The service owns the discovery: it lists the dir, classifies the SWUs
//! against the *running* version, refuses an ambiguous set whole, and installs
//! at most one SWU — one `swupdate` run, one reboot.
//!
//! The classification is one rule per case:
//!
//! - a `.swu` (delta or `.full.swu`) that is not newer than the running version
//!   is ignored — it is the image already installed, or an old one;
//! - a newer `.swu` on the running channel is the candidate; one from another
//!   channel is ignored to prevent accidental cross-channel updates;
//! - two newer candidates are ambiguous and the whole set is refused.
//!
//! Nothing newer is `staged-noop`: the normal post-success state, terminal
//! rather than idle so the outcome is final instead of waiting out an install
//! liveness window.

use std::fs;
use std::io;

use crate::version::{channel_of, cmp_version, normalize_base, version_from_asset_name};

/// What the artifacts staged in the component dir resolve to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StagedPlan {
    /// Nothing newer than the running version: the normal post-success state.
    Noop,
    /// Exactly one newer SWU. `version` is the token the install tail publishes.
    Full { artifact: String, version: String },
}

/// Why a staged drop was refused before anything was installed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StagedError {
    /// The component dir could not be listed.
    ReadFailed(String),
    /// The running version is unknown, so nothing can be shown to be newer.
    NoRunningVersion(String),
    /// The set is ambiguous: more than one newer image.
    Refused(String),
}

impl StagedError {
    /// The published `ota:error:<c>` code for a staged-update refusal.
    pub fn code(&self) -> &'static str {
        match self {
            StagedError::ReadFailed(_) => "staged-read-failed",
            StagedError::NoRunningVersion(_) => "no-running-version",
            StagedError::Refused(_) => "staged-updates-refused",
        }
    }
}

impl std::fmt::Display for StagedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StagedError::ReadFailed(m)
            | StagedError::NoRunningVersion(m)
            | StagedError::Refused(m) => f.write_str(m),
        }
    }
}

/// List the `.swu` files in `dir`, sorted. Both a delta `.swu` and a
/// `.full.swu` end in `.swu`; a partial transfer (`*.swu.part`) is not
/// installable and is skipped. A missing directory returns an empty list rather
/// than an error (it is created on first use).
pub fn list(dir: &str) -> Result<Vec<String>, io::Error> {
    let mut swus = Vec::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(swus),
        Err(e) => return Err(e),
    };
    for entry in entries.flatten() {
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.ends_with(".swu") {
            swus.push(format!("{dir}/{name}"));
        }
    }
    swus.sort();
    Ok(swus)
}

/// Classify the staged SWUs against `running` and decide what to install.
pub fn plan(running: &str, swus: &[String]) -> Result<StagedPlan, StagedError> {
    let running = running.trim();
    if running.is_empty() {
        return Err(StagedError::NoRunningVersion(
            "cannot determine the running version".into(),
        ));
    }
    let newer = newer_candidates(running, swus);
    match newer.len() {
        0 => Ok(StagedPlan::Noop),
        1 => {
            let artifact = newer[0].0.clone();
            let version = newer[0].1.clone();
            Ok(StagedPlan::Full { artifact, version })
        }
        n => Err(StagedError::Refused(format!(
            "{n} images newer than the running version are staged; \
             it is ambiguous which one to install"
        ))),
    }
}

/// The staged SWUs that are newer than `running` on its own channel, as
/// `(path, lowercase version token)`.
fn newer_candidates(running: &str, swus: &[String]) -> Vec<(String, String)> {
    let channel = channel_of(running);
    let base = normalize_base(running, channel);
    let mut newer = Vec::new();
    for path in swus {
        let target = version_from_asset_name(path).to_ascii_lowercase();
        if target.is_empty() || channel_of(&target) != channel {
            continue;
        }
        if cmp_version(&target, &base) <= 0 {
            continue;
        }
        newer.push((path.clone(), target));
    }
    newer.sort_by(|a, b| cmp_version(&a.1, &b.1).cmp(&0));
    newer
}

#[cfg(test)]
#[path = "../tests/unit/staged.rs"]
mod tests;
