//! Time-sync evidence and the wall-clock guard.
//!
//! Two independent signals can make the wall clock trustworthy: a GPS
//! `chronyc settime` confirmed by `scootie-modem` (`gps.synced-at`, or
//! settime-confirmed `gps.active`), or NTP (`chronyc tracking` naming a real
//! external reference). Both require the clock to be past a plausibility floor
//! derived from the image build time and the saved clock. Once evidence is
//! accepted the [`ClockGuard`] anchors wall time against `CLOCK_BOOTTIME`:
//! `CLOCK_REALTIME` may freeze across suspend while boot time keeps advancing,
//! and that divergence is what suppresses a scheduled hibernation on a stale
//! clock.
//!
//! All probes are injectable ([`ClockSources`]) so tests never read the host's
//! `/etc` or run a real `chronyc`; a failed probe is evidence `false`, never a
//! panic.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Slack absorbed by the clock guard for NTP slew and initial anchor offset;
/// also bounds the shortest suspend divergence the guard can detect.
pub const CLOCK_GUARD_SLACK_MS: i64 = 120_000;

/// Image build time (epoch seconds).
pub const BUILD_TIMESTAMP_PATH: &str = "/etc/build-timestamp";
/// Persistent synthetic clock timestamp (epoch seconds).
pub const SCOOTIE_HWCLOCK_PATH: &str = "/data/scootie/hwclock";
/// Timeout for `chronyc tracking`.
pub const CHRONYC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// `CLOCK_REALTIME` in epoch milliseconds, or `None` when the wall clock is
/// before the Unix epoch (an unset RTC on a host that never ran):
/// `SystemTime::now()` reports exactly that as an error. This is the only
/// source of real wall time; the service itself starts at wall 0 and only
/// carries time forward between ticks.
pub fn system_wall_ms() -> Option<i64> {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    i64::try_from(since.as_millis()).ok()
}

/// The plausibility floor: the newer valid epoch timestamp from the image
/// build stamp and persistent synthetic clock, in milliseconds. Neither file
/// is evidence that time has been synchronized. `None` disables the floor check.
pub fn load_floor(root: &Path) -> Option<i64> {
    [BUILD_TIMESTAMP_PATH, SCOOTIE_HWCLOCK_PATH]
        .iter()
        .filter_map(|p| std::fs::read_to_string(under(root, p)).ok())
        .filter_map(|t| parse_build_timestamp(&t))
        .max()
}

/// Join an absolute constant under a fake root: `Path::join` with an absolute
/// argument would discard the root and silently read the host's real `/etc`.
fn under(root: &Path, abs: &str) -> PathBuf {
    root.join(abs.strip_prefix('/').unwrap_or(abs))
}

/// The image build time (epoch seconds) as epoch milliseconds.
pub fn parse_build_timestamp(text: &str) -> Option<i64> {
    let secs = text.trim().parse::<i64>().ok()?;
    (secs > 0).then(|| secs.checked_mul(1000)).flatten()
}

/// Whether the wall clock is at least as new as the floor; `None` disables it.
pub fn clock_plausible(now_ms: i64, floor_ms: Option<i64>) -> bool {
    match floor_ms {
        Some(floor) => now_ms >= floor,
        None => true,
    }
}

/// `timeSyncEvidence`: a plausible clock and at least one real source.
pub fn time_sync_evidence(now_ms: i64, floor_ms: Option<i64>, gps: bool, ntp: bool) -> bool {
    clock_plausible(now_ms, floor_ms) && (gps || ntp)
}

/// The `Reference ID` and `Leap status` fields of `chronyc tracking`.
pub fn parse_chrony_tracking(out: &str) -> (String, String) {
    let mut ref_id = String::new();
    let mut leap = String::new();
    for line in out.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        match key.trim() {
            "Reference ID" => {
                ref_id = value.split_whitespace().next().unwrap_or("").to_string();
            }
            "Leap status" => leap = value.trim().to_string(),
            _ => {}
        }
    }
    (ref_id, leap)
}

/// Whether a chrony reference ID is a local pseudo-source (loopback,
/// unspecified, or empty) rather than a real external reference. A bare
/// hostname is treated as real.
pub fn is_pseudo_ref_id(refid: &str) -> bool {
    let refid = refid.trim();
    if refid.is_empty() {
        return true;
    }
    let ip: Option<[u8; 4]> = if refid.contains('.') {
        parse_ipv4(refid)
    } else if refid.len() <= 8 {
        u32::from_str_radix(refid, 16).ok().map(|v| v.to_be_bytes())
    } else {
        None
    };
    match ip {
        None => false,
        Some([127, _, _, _]) | Some([0, 0, 0, 0]) => true,
        Some(_) => false,
    }
}

fn parse_ipv4(s: &str) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    let mut parts = 0;
    for part in s.split('.') {
        if parts == 4 || part.is_empty() || part.len() > 3 {
            return None;
        }
        out[parts] = part.parse::<u8>().ok()?;
        parts += 1;
    }
    (parts == 4).then_some(out)
}

/// `ntpSynced`: chronyd converged on a real external source.
pub fn ntp_synced(tracking: &str) -> bool {
    let (ref_id, leap) = parse_chrony_tracking(tracking);
    leap == "Normal" && !is_pseudo_ref_id(&ref_id)
}

/// Anchors a validated wall-clock reading together with `CLOCK_BOOTTIME`.
#[derive(Debug, Default, Clone, Copy)]
pub struct ClockGuard {
    anchor: Option<(i64, u64)>,
}

impl ClockGuard {
    pub fn new() -> ClockGuard {
        ClockGuard { anchor: None }
    }

    /// Anchor the guard. Called only for accepted time-sync evidence.
    pub fn mark(&mut self, wall_ms: i64, boot_ms: u64) {
        self.anchor = Some((wall_ms, boot_ms));
    }

    /// Whether the wall clock kept pace with boot time since the anchor. False
    /// until marked; the 120 s slack absorbs NTP slew.
    pub fn valid(&self, wall_ms: i64, boot_ms: u64) -> bool {
        let Some((anchor_wall, anchor_boot)) = self.anchor else {
            return false;
        };
        let expected = anchor_wall as i128 + (boot_ms as i128 - anchor_boot as i128);
        wall_ms as i128 + CLOCK_GUARD_SLACK_MS as i128 >= expected
    }
}

/// The injectable probe boundary: the filesystem root, the `CLOCK_BOOTTIME`
/// reading and `chronyc tracking`.
#[derive(Clone)]
pub struct ClockSources {
    root: PathBuf,
    boot: Arc<dyn Fn() -> Option<u64> + Send + Sync>,
    chrony: Arc<dyn Fn() -> Option<String> + Send + Sync>,
}

impl ClockSources {
    /// The real probes: `CLOCK_BOOTTIME` and `chronyc tracking`.
    pub fn production(root: PathBuf) -> ClockSources {
        ClockSources {
            root,
            boot: Arc::new(boot_elapsed_ms),
            chrony: Arc::new(|| run_tracking_cmd("chronyc")),
        }
    }

    /// Test probes: a fake root and scripted boot/NTP readings.
    pub fn injected(
        root: PathBuf,
        boot: impl Fn() -> Option<u64> + Send + Sync + 'static,
        chrony: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) -> ClockSources {
        ClockSources {
            root,
            boot: Arc::new(boot),
            chrony: Arc::new(chrony),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `CLOCK_BOOTTIME` in milliseconds, or `None` when the clock is
    /// unavailable.
    pub fn boot_elapsed_ms(&self) -> Option<u64> {
        (self.boot)()
    }

    /// `chronyc tracking` output, or `None` when the binary is missing, fails
    /// or exceeds the 2 s timeout.
    pub fn chrony_tracking(&self) -> Option<String> {
        (self.chrony)()
    }
}

/// `CLOCK_BOOTTIME` in milliseconds (suspend-inclusive).
pub fn boot_elapsed_ms() -> Option<u64> {
    scootie_bus::sys::try_boottime_ms()
}

/// Run `<bin> tracking` with a hard timeout, killing and reaping the child on
/// timeout or wait error.
fn run_tracking_with(bin: &str, timeout: Duration) -> Result<String, String> {
    let mut child = Command::new(bin)
        .arg("tracking")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawning {bin} tracking: {e}"))?;

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "{bin} tracking timed out after {} ms",
                        timeout.as_millis()
                    ));
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{bin} tracking wait failed: {e}"));
            }
        }
    };

    if !status.success() {
        return Err(format!("{bin} tracking exited with {status}"));
    }

    let mut buf = Vec::new();
    if let Some(mut stdout) = child.stdout.take() {
        stdout
            .read_to_end(&mut buf)
            .map_err(|e| format!("reading {bin} tracking stdout: {e}"))?;
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Run `<bin> tracking` with the 2 s deadline. A missing binary or a non-zero
/// exit is evidence `false`, never a panic.
fn run_tracking_cmd(bin: &str) -> Option<String> {
    run_tracking_with(bin, CHRONYC_TIMEOUT).ok()
}

#[cfg(test)]
#[path = "../tests/unit/clock.rs"]
mod tests;
