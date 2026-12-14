//! The transport seam: network, HTTP and block-device access.
//!
//! The service is never mocked — only the *hardware/network* is. This trait is
//! the second side of that line, the same shape `scootie-battery` uses for its
//! `NfcDevice`: the scenario drives a scripted transport, and the on-target
//! driver (real HTTP, `/usr/share/boot-assets`, the installed `swupdate` binary
//! and the U-Boot environment) is the image/HIL seam. Board-to-board DBC delta
//! bytes are served over HTTP ranges by the MDB's `dbc_peer_server` on
//! `192.168.7.1:9180` while `vehicle.dbc-updating` is active.
//!
//! [`UpdateTransport::install`] runs `swupdate` against the inactive A/B
//! collection through [`crate::swupdate`].

use crate::swupdate::SourceKind;

/// One release entry described by the release index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub channel: String,
    pub tag: String,
    /// `artifact_depends.device_type` the asset is built for (`variant_id`).
    pub variant: String,
    pub asset_name: String,
    pub asset_url: String,
    pub size: u64,
    /// Hex SHA-256 from the channel JSON; empty when the manifest provides no
    /// checksum.
    pub sha256: String,
}

impl Release {
    pub fn sha256_ref(&self) -> Option<String> {
        checksum_ref(&self.sha256)
    }
}

fn checksum_ref(hex: &str) -> Option<String> {
    if hex.is_empty() {
        None
    } else {
        Some(format!("sha256:{hex}"))
    }
}

/// The release index: `latest.json` (one release per channel) plus the
/// per-channel lists a channel switch is resolved from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReleaseIndex {
    pub latest: Vec<Release>,
    pub per_channel: std::collections::BTreeMap<String, Vec<Release>>,
    /// Peer-board releases carried in the same index (e.g. DBC entries read by
    /// the MDB for preflight).
    pub peer_latest: Vec<Release>,
    /// All channel names present in `latest.json`.
    pub channels: std::collections::BTreeSet<String>,
}

impl ReleaseIndex {
    /// The newest release carried for `channel`.
    pub fn latest_for(&self, channel: &str) -> Option<&Release> {
        self.latest
            .iter()
            .find(|r| r.channel == channel)
            .or_else(|| self.per_channel.get(channel).and_then(|v| v.first()))
    }

    /// The newest DBC release carried for `channel` (from `peer_latest`,
    /// falling back to a DBC entry in `latest`).
    pub fn dbc_latest_for(&self, channel: &str) -> Option<&Release> {
        self.peer_latest
            .iter()
            .find(|r| r.channel == channel)
            .or_else(|| {
                self.latest.iter().find(|r| {
                    r.channel == channel && crate::http::variant_matches(&r.variant, "dbc")
                })
            })
    }

    /// Whether `channel` is carried in the index at all.
    pub fn has_channel(&self, channel: &str) -> bool {
        self.channels.contains(channel)
            || self.latest.iter().any(|r| r.channel == channel)
            || self.peer_latest.iter().any(|r| r.channel == channel)
            || self.per_channel.contains_key(channel)
    }
}

/// One decision snapshot: durable install state plus the running rootfs version.
/// Reboot/commit predicates are derived, never stored as independent flags.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdateState {
    pub observation: UpdateObservation,
    pub running_version: String,
}

/// The authoritative phase of the last install, decoded from the durable
/// install record ([`crate::installstate`]). This, not a computed boolean, is
/// the fact the service branches on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UpdatePhase {
    /// No install in flight: the rootfs is settled.
    #[default]
    NoUpdate,
    /// An artifact is installed into the other slot and running: the trial boot
    /// the commit gate judges.
    NeedsCommit,
    /// An install was armed and never reported: refuse, never re-install.
    Inconsistent,
}

/// What the durable install record says: phase plus the artifact/version
/// identities it names.
///
/// Deliberately carries **no** `needs_reboot`/`needs_commit`: those are
/// service-facing projections of this observation *plus the running version*
/// ([`UpdateState::from_observation`]), because an install is recorded
/// before the reboot and a lone predicate would report a pending reboot for an
/// install that is still in flight.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdateObservation {
    pub phase: UpdatePhase,
    /// The artifact the last committed install landed on.
    pub committed_artifact: String,
    pub committed_version: String,
    /// The artifact installed and awaiting its verdict.
    pub pending_artifact: String,
    pub pending_version: String,
}

/// One gate probe's outcome. `name` is a stable string so the timeout reason
/// can name the first failing probe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeResult {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

impl UpdateState {
    pub fn settled(&self) -> bool {
        self.observation.phase == UpdatePhase::NoUpdate
    }

    pub fn needs_commit(&self) -> bool {
        self.observation.phase == UpdatePhase::NeedsCommit
            && same_version(&self.running_version, &self.observation.pending_version)
    }

    pub fn needs_reboot(&self) -> bool {
        self.observation.phase == UpdatePhase::NeedsCommit
            && !self.needs_commit()
            && same_version(&self.running_version, &self.observation.committed_version)
    }

    pub fn from_observation(observation: &UpdateObservation, running_version: &str) -> Self {
        Self {
            observation: observation.clone(),
            running_version: running_version.into(),
        }
    }
}

/// Compare two observed version strings (trimmed, case-insensitive).
pub fn same_version(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

/// A transport failure. The variant decides the published error code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceError {
    /// The index could not be fetched.
    Network(String),
    /// A staged/local file is missing.
    Missing(String),
    /// The artifact did not match its expected checksum.
    ChecksumMismatch(String),
    /// The install failed.
    InstallFailed(String),
    /// The artifact does not fit its slot.
    ArtifactTooLarge(String),
    /// A boot-region write failed.
    BootWrite(String),
}

impl std::fmt::Display for DeviceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeviceError::Network(m) => write!(f, "network: {m}"),
            DeviceError::Missing(m) => write!(f, "missing: {m}"),
            DeviceError::ChecksumMismatch(m) => write!(f, "checksum mismatch: {m}"),
            DeviceError::InstallFailed(m) => write!(f, "install failed: {m}"),
            DeviceError::ArtifactTooLarge(m) => write!(f, "artifact too large: {m}"),
            DeviceError::BootWrite(m) => write!(f, "boot write: {m}"),
        }
    }
}

impl DeviceError {
    /// The published `ota:error:<c>` code for a download-phase failure.
    pub fn download_code(&self) -> &'static str {
        "download-failed"
    }

    /// A TLS handshake refused a certificate that is "not valid yet": the
    /// local clock is behind the certificate's issue time. This is what an
    /// unsynchronised clock looks like from the network side (rustls'
    /// `CertificateError::NotValidYet` reaches us only as text through ureq).
    pub fn is_certificate_not_valid_yet(&self) -> bool {
        matches!(self, DeviceError::Network(m) if m.contains("certificate not valid yet"))
    }

    /// The published code for an install-phase failure.
    pub fn install_code(&self) -> &'static str {
        match self {
            DeviceError::ArtifactTooLarge(_) => "image-too-large",
            _ => "install-failed",
        }
    }
}

/// What the service needs from the outside world.
pub trait UpdateTransport {
    /// Fetch the release index (`latest.json` + the channel lists).
    fn release_index(&mut self) -> Result<ReleaseIndex, DeviceError>;

    /// A local file's size, or `None` when it is not there.
    fn local_file_size(&mut self, path: &str) -> Result<Option<u64>, DeviceError>;

    /// Open a download (`GET` + resume); returns the total size in bytes.
    fn download_open(
        &mut self,
        url: &str,
        dest: &str,
        resume_from: u64,
    ) -> Result<u64, DeviceError>;

    /// One bounded download step: `(bytes done so far, complete)`.
    fn download_step(&mut self, url: &str, max_bytes: u64) -> Result<(u64, bool), DeviceError>;

    /// Verify a local artifact's SHA-256 (`"sha256:<hex>"` or `"<hex>"`).
    ///
    /// The service verifies a staged SWU against its expected digest through
    /// this method **before** [`UpdateTransport::install`] is ever called.
    fn verify_sha256(&mut self, path: &str, expected: &str) -> Result<(), DeviceError>;

    /// Install a staged SWU into the inactive A/B collection — the board seam.
    /// `source` names where its image bytes come from, for the loopback range
    /// server and the published status.
    fn install(&mut self, swu: &str, source: SourceKind) -> Result<(), DeviceError>;

    /// The durable install state: which artifact was committed, which is on
    /// trial.
    fn update_state(&mut self) -> Result<UpdateState, DeviceError>;

    /// The running slot identity, independent of the install record.
    fn running_version(&mut self) -> Result<String, DeviceError> {
        self.update_state().map(|state| state.running_version)
    }

    /// Commit the pending rootfs (keep the freshly booted slot), identified by
    /// its version token.
    fn commit(&mut self, version: &str) -> Result<(), DeviceError>;

    /// Initiate a rollback before rebooting (point the bootloader back to the
    /// previous slot while preserving the pending record for post-reboot
    /// reconciliation).
    fn rollback(&mut self) -> Result<(), DeviceError>;

    /// Finalize a rollback after the device has already rebooted (or is held
    /// without rebooting): ensure the boot environment points to the good
    /// committed slot without flipping back into a broken slot, clear
    /// `upgrade_available`, and clear the pending install record.
    ///
    /// Default delegates to [`UpdateTransport::rollback`] for scripted test
    /// transports.
    fn finalize_rollback(&mut self) -> Result<(), DeviceError> {
        self.rollback()
    }

    /// Whether U-Boot is currently armed to boot the inactive slot on the next
    /// reboot (`upgrade_available=1` and `mender_boot_part` points to the other
    /// slot). Returns `None` when unknown (e.g. scripted test transports).
    fn boot_upgrade_armed(&mut self) -> Option<bool> {
        None
    }

    /// Trigger a local OS reboot on boards without a local power-manager (the
    /// DBC has no `scootie-pm`; its bus bridges to the MDB, so pushing
    /// `scooter:power reboot` would reboot the MDB instead).
    ///
    /// Returns `None` when the transport does not own local reboots (MDB or
    /// scripted test transports, which fall back to `scooter:power`).
    fn local_reboot(&mut self) -> Option<Result<(), DeviceError>> {
        None
    }

    /// Apply the effective release-index base URL (live setting over CLI over
    /// default). Default is a no-op for scripted transports.
    fn set_releases_url(&mut self, _url: &str) {}

    /// Whether the system clock is synchronised, so TLS certificate validity
    /// can be judged. A channel check waits (bounded) for this before it
    /// fetches the release index: right after boot the DBC runs on its image
    /// floor until chrony has synced from the MDB. Default `true` for scripted
    /// transports.
    fn clock_synced(&mut self) -> bool {
        true
    }
    /// `true` when the U-Boot boot region already carries the local assets.
    fn boot_up_to_date(&mut self) -> Result<bool, DeviceError>;

    /// The packaged boot asset's identity (lowercase hex SHA-256), or `None`
    /// when the image carries no boot-asset bundle.
    ///
    /// Computing it reads and validates `manifest.sha256` and the i.MX IVT-v2
    /// structure (the IVT-v2 check), so a service that records the identity refuses a
    /// corrupt bundle before the transport opens the region. The default is
    /// `None` — "no assets baked into this image" — never a fabricated
    /// identity.
    fn boot_asset_identity(&mut self) -> Result<Option<String>, DeviceError> {
        Ok(None)
    }

    /// Write the U-Boot boot region from the local boot assets.
    fn boot_write(&mut self) -> Result<(), DeviceError>;

    // --- Device seam: staged drops, install observation and gate probes. ---
    //
    // Every method below has an honest default refusal so all transports keep
    // compiling; a device that owns the behaviour overrides the methods it
    // needs (installed/staged+boot, gate probes). A default returns
    // `DeviceError::Missing` — never a fabricated success.

    /// Scan `dir` for staged `.swu` files, sorted.
    fn list_staged(&mut self, dir: &str) -> Result<Vec<String>, DeviceError> {
        let _ = dir;
        Err(not_implemented("list_staged"))
    }

    /// The durable install record: phase plus committed/pending identities.
    fn observe_install(&mut self) -> Result<UpdateObservation, DeviceError> {
        Err(not_implemented("observe_install"))
    }

    /// The current boot identity (`/proc/sys/kernel/random/boot_id`).
    fn read_boot_id(&mut self) -> Result<String, DeviceError> {
        Err(not_implemented("read_boot_id"))
    }

    /// Run the commit gate's probes (on-target only; scripted in the harness).
    fn probe_gate(
        &mut self,
        cfg: &crate::config::ServiceConfig,
    ) -> Result<Vec<ProbeResult>, DeviceError> {
        let _ = cfg;
        Err(not_implemented("probe_gate"))
    }
}

/// The honest refusal a transport returns for a seam it does not implement.
fn not_implemented(method: &str) -> DeviceError {
    DeviceError::Missing(format!("{method}: not implemented by this transport"))
}

#[cfg(test)]
#[path = "../tests/unit/device.rs"]
mod tests;
