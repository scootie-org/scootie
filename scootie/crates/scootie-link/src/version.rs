//! `version` — board release, kernel, and OTP serial publisher.
//!
//! Reads `/etc/os-release`, kernel release/module state, and i.MX OTP serial
//! fuses, publishing them to the board's `version:{mdb,dbc}` bus state key.
//! Publishes `kernel_release`, `kernel_modules`, `kernel_check`,
//! `kernel_check_detail`, `serial_number`, and `serial_number_real` alongside
//! the lowercased `/etc/os-release` map.
//!
//! OTP absence is **not** a boot failure: both serial fields are omitted (with
//! a warning) while the os-release and kernel fields are still published.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::{mpsc, Arc};
use std::time::Duration;

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;

use crate::plan::Role;
use crate::tools::Paths;

/// The i.MX OCOTP NVMEM device; words are read directly from its fuse offsets.
const NVMEM: &str = "/sys/bus/nvmem/devices/imx-ocotp0/nvmem";
/// Sysfs OTP attributes used as a fallback when NVMEM is unavailable.
const OTP_CFG0: &str = "/sys/fsl_otp/HW_OCOTP_CFG0";
const OTP_CFG1: &str = "/sys/fsl_otp/HW_OCOTP_CFG1";

pub struct Version {
    pub role: Role,
    pub socket: PathBuf,
    pub paths: Paths,
}

/// Why one publish attempt failed. `Transient` is retried (bus connect/push,
/// or the per-attempt deadline expiring); `Permanent` is not (e.g. an
/// unreadable `/etc/os-release`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptError {
    Transient(String),
    Permanent(String),
}

impl AttemptError {
    pub fn message(&self) -> &str {
        match self {
            AttemptError::Transient(m) | AttemptError::Permanent(m) => m,
        }
    }
}

/// The boot oneshot's retry shape. `delays[i]` is the wait before attempt
/// `i`; `deadline` bounds one total attempt across connect/push retries so a
/// stalled broker cannot hold the s6 `default` bundle transition forever.
pub struct AttemptPolicy<'a> {
    pub attempts: usize,
    pub delays: &'a [Duration],
    pub deadline: Duration,
}

/// DBC: 3 attempts, 0/1/2 s apart, 2 s each → 9 s worst case, inside the 10 s
/// boot-hold budget.
const DBC_DELAYS: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_secs(1),
    Duration::from_secs(2),
];
/// MDB: one attempt.
const MDB_DELAYS: [Duration; 1] = [Duration::ZERO];

pub fn policy_for(role: Role) -> AttemptPolicy<'static> {
    match role {
        Role::Dbc => AttemptPolicy {
            attempts: 3,
            delays: &DBC_DELAYS,
            deadline: Duration::from_secs(2),
        },
        Role::Mdb => AttemptPolicy {
            attempts: 1,
            delays: &MDB_DELAYS,
            deadline: Duration::from_secs(2),
        },
    }
}

/// Run `attempt` under `policy`. Each attempt runs on its own worker thread so
/// the caller can bound it with `recv_timeout`; on expiry the worker is
/// **abandoned**, never joined — it stays blocked in the bus read and process
/// exit kills it. A late publish from an abandoned worker is harmless: the map
/// is fixed and `state_push` is idempotent.
pub fn retry<T, F>(policy: &AttemptPolicy<'_>, attempt: F) -> Result<T, AttemptError>
where
    T: Send + 'static,
    F: Fn() -> Result<T, AttemptError> + Send + Sync + 'static,
{
    if policy.attempts == 0 {
        return Err(AttemptError::Permanent(
            "retry policy has no attempts".into(),
        ));
    }
    let attempt = Arc::new(attempt);
    let mut last = None;
    for i in 0..policy.attempts {
        std::thread::sleep(policy.delays.get(i).copied().unwrap_or_default());
        let (tx, rx) = mpsc::channel();
        let worker = Arc::clone(&attempt);
        std::thread::spawn(move || {
            let _ = tx.send(worker());
        });
        let failure = match rx.recv_timeout(policy.deadline) {
            Ok(Ok(value)) => return Ok(value),
            Ok(Err(AttemptError::Permanent(e))) => return Err(AttemptError::Permanent(e)),
            Ok(Err(AttemptError::Transient(e))) => AttemptError::Transient(e),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                AttemptError::Transient(format!("no reply within {:?}", policy.deadline))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                AttemptError::Transient("attempt worker died".into())
            }
        };
        log::warn!(
            "scootie-link: attempt {}/{} failed: {}",
            i + 1,
            policy.attempts,
            failure.message()
        );
        last = Some(failure);
    }
    Err(last.unwrap_or_else(|| AttemptError::Transient("no attempt ran".into())))
}

impl Version {
    /// The registry key this board's release metadata lands in
    /// (`scootie/schema/state-keys.capnp`: `versionDbc` / `versionMdb`).
    pub fn key(&self) -> StateKey {
        match self.role {
            Role::Dbc => StateKey::VersionDbc,
            Role::Mdb => StateKey::VersionMdb,
        }
    }

    pub fn run(&self) -> i32 {
        self.run_with_policy(&policy_for(self.role))
    }

    pub fn run_with_policy(&self, policy: &AttemptPolicy<'_>) -> i32 {
        // The map is fixed for the process (the release cannot change under a
        // boot step), so it is read once: an unreadable `os-release` is the
        // single immediate failure and never spends an attempt.
        let fields = match field_map(&self.paths) {
            Ok(fields) => Arc::new(fields),
            Err(e) => {
                log::error!("version metadata unavailable: {e}");
                return 1;
            }
        };

        let socket = self.socket.clone();
        let key = self.key();
        let attempt_fields = Arc::clone(&fields);
        match retry(policy, move || {
            let mut client = Client::connect(&socket).map_err(|e| {
                AttemptError::Transient(format!(
                    "cannot reach the bus at {}: {e}",
                    socket.display()
                ))
            })?;
            client
                .state_push(key, &attempt_fields)
                .map(|changed| changed.len())
                .map_err(|e| {
                    AttemptError::Transient(format!(
                        "publishing {}: {e}",
                        scootie_bus::state_key_wire(key)
                    ))
                })
        }) {
            Ok(count) => {
                log::info!(
                    "published {count} fields to {}",
                    scootie_bus::state_key_wire(key)
                );
                0
            }
            Err(e) => {
                match &e {
                    AttemptError::Transient(message) => log::warn!(
                        "version publication deferred for {}: {message}",
                        scootie_bus::state_key_wire(key)
                    ),
                    AttemptError::Permanent(message) => log::error!(
                        "version publication failed for {}: {message}",
                        scootie_bus::state_key_wire(key)
                    ),
                }
                // A transient bus failure is NOT a boot failure: the DBC broker
                // is a pure bridge with no local state, so until the MDB peer
                // is reachable every local client connection is reset by design
                // — and the USB link comes up asynchronously, later than this
                // oneshot. Exiting non-zero here fails the s6 `default` bundle
                // and stops later oneshots on an otherwise healthy boot.
                //
                // The publication is not lost: `manage` runs `publish_if_changed`
                // at the start of every bus session (`src/link.rs`), so the map
                // lands as soon as the peer/broker is reachable. `Permanent`
                // stays fatal — an unreadable `/etc/os-release` or a policy
                // with no attempts is a packaging/config bug.
                match e {
                    AttemptError::Transient(_) => 0,
                    AttemptError::Permanent(_) => 1,
                }
            }
        }
    }

    /// Publish the board's version map only when the key needs it: absent or
    /// incomplete — missing/empty `version_id`, `kernel_release`, or
    /// `kernel_check` (see `REQUIRED_FIELDS`) — or any fresh field is missing
    /// from the key or differs from the fresh value. A key that already
    /// matches every fresh field is left untouched; an intentionally empty
    /// `kernel_check_detail` and legitimately absent serial fields are not
    /// treated as absence on their own. Called at the start of every `manage`
    /// bus session.
    pub fn publish_if_changed(&self, client: &mut Client) -> Result<bool, String> {
        let existing = client.state_get(self.key())?;
        let fields = field_map(&self.paths)?;
        if !needs_publish(&existing, &fields) {
            return Ok(false);
        }
        client.state_push(self.key(), &fields)?;
        Ok(true)
    }
}

/// Fields that must be present and non-empty before a key counts as published.
/// `kernel_check_detail` is deliberately absent from this list: it is empty
/// whenever the check is `ok`, i.e. its emptiness is not absence. The serial
/// fields are likewise omitted because OTP may legitimately be unavailable.
const REQUIRED_FIELDS: [&str; 3] = ["version_id", "kernel_release", "kernel_check"];

/// Whether the board's key needs a publish: any required field is absent or
/// empty, or any fresh field is missing from the key or differs from its
/// current value. A stale complete key (e.g. from a previous release) is thus
/// refreshed, while an identical one is left untouched.
fn needs_publish(existing: &Hash, fresh: &[(String, Val)]) -> bool {
    REQUIRED_FIELDS.iter().any(|name| {
        existing
            .get(*name)
            .map(|v| v.to_string().trim().is_empty())
            .unwrap_or(true)
    }) || fresh
        .iter()
        .any(|(name, value)| existing.get(name) != Some(value))
}

/// Build the full published version map. Returns `Err` when `/etc/os-release`
/// is unreadable or carries no fields. Every path is resolved through
/// [`Paths`], so tests drive this against a temp sysroot without touching the
/// host.
pub fn field_map(paths: &Paths) -> Result<Vec<(String, Val)>, String> {
    let path = paths.root("/etc/os-release");
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut fields: Vec<(String, Val)> = parse_os_release(&text)
        .into_iter()
        .map(|(k, v)| (k, Val::Text(v)))
        .collect();
    if fields.is_empty() {
        return Err(format!("{} carried no fields", path.display()));
    }
    fields.extend(
        kernel_fields(paths)
            .into_iter()
            .map(|(k, v)| (k, Val::Text(v))),
    );
    fields.extend(
        serial_fields(paths)
            .into_iter()
            .map(|(k, v)| (k, Val::Text(v))),
    );
    Ok(fields)
}

/// The running kernel's release name (trimmed), or `""` when unreadable (in
/// which case `check_kernel` marks the check `unknown`).
pub fn kernel_release(paths: &Paths) -> String {
    std::fs::read_to_string(paths.root("/proc/sys/kernel/osrelease"))
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Report the running kernel, its module tree, and whether they agree.
pub fn check_kernel(paths: &Paths, release: &str) -> Vec<(String, String)> {
    let mut fields = vec![
        ("kernel_release".to_string(), release.to_string()),
        ("kernel_check".to_string(), "ok".to_string()),
        ("kernel_modules".to_string(), "ok".to_string()),
        ("kernel_check_detail".to_string(), String::new()),
    ];
    if release.is_empty() {
        for (k, v) in fields.iter_mut() {
            if k == "kernel_check" || k == "kernel_modules" {
                *v = "unknown".to_string();
            }
        }
        return fields;
    }

    let modules = paths.root(&format!("/lib/modules/{release}"));
    if !modules.is_dir() {
        fields[1].1 = "skew".to_string();
        fields[2].1 = "missing".to_string();
        fields[3].1 =
            format!("no /lib/modules/{release}: drivers that are not built in cannot load");
    }
    fields
}

/// The serial fields, or nothing at all (both words must be readable).
pub fn serial_fields(paths: &Paths) -> Vec<(String, String)> {
    let Some((cfg0, cfg1)) = identifier_hex(paths) else {
        log::warn!(
            "scootie-link: device OTP serial unavailable; omitting serial_number and serial_number_real"
        );
        return Vec::new();
    };
    let (Some(v0), Some(v1)) = (
        u64::from_str_radix(&cfg0, 16).ok(),
        u64::from_str_radix(&cfg1, 16).ok(),
    ) else {
        log::warn!("cannot parse device OTP identifier; omitting serial fields");
        return Vec::new();
    };
    vec![
        ("serial_number".to_string(), (v0 + v1).to_string()),
        // High word first.
        ("serial_number_real".to_string(), format!("{cfg1}{cfg0}")),
    ]
}

/// `(cfg0, cfg1)` as lowercase hex, NVMEM first and the sysfs OTP attributes as
/// the fallback for each word independently.
fn identifier_hex(paths: &Paths) -> Option<(String, String)> {
    let cfg0 = nvmem_word(paths, 4).or_else(|| otp_word(paths, OTP_CFG0))?;
    let cfg1 = nvmem_word(paths, 8).or_else(|| otp_word(paths, OTP_CFG1))?;
    Some((cfg0, cfg1))
}

/// One four-byte fuse word at `offset`, formatted little-endian (`bytes 3,2,1,0`).
fn nvmem_word(paths: &Paths, offset: u64) -> Option<String> {
    let mut file = File::open(paths.root(NVMEM)).ok()?;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = [0u8; 4];
    file.read_exact(&mut buf).ok()?;
    Some(format!(
        "{:02x}{:02x}{:02x}{:02x}",
        buf[3], buf[2], buf[1], buf[0]
    ))
}

/// A sysfs `HW_OCOTP_CFG*` attribute: trimmed, lowercased, `0x` stripped.
fn otp_word(paths: &Paths, path: &str) -> Option<String> {
    let text = std::fs::read_to_string(paths.root(path)).ok()?;
    let value = text.trim().to_ascii_lowercase();
    let value = value.strip_prefix("0x").unwrap_or(&value);
    (!value.is_empty()).then(|| value.to_string())
}

fn kernel_fields(paths: &Paths) -> Vec<(String, String)> {
    check_kernel(paths, &kernel_release(paths))
}

/// Parse `/etc/os-release`: `KEY=value` lines, keys lowercased, surrounding
/// quotes stripped, blank and comment lines skipped.
pub fn parse_os_release(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        out.push((key, v.trim().trim_matches('"').to_string()));
    }
    out
}

#[cfg(test)]
#[path = "../tests/unit/version.rs"]
mod tests;
