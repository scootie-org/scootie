//! Retained-clock (nRF RTC), trusted-time monitor (GPS/NTP), system clock
//! restoration, and synthetic `/data/scootie/hwclock` persistence.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use scootie_bus::broker::Val;
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;

use crate::cbor::{self, Value};
use crate::consts::*;
use crate::link::NrfLink;
use crate::usock;

use super::Service;

/// Maximum backward clock correction (in seconds) permitted via owner-authenticated
/// `system.time_set`. `GrantStore::high_water_s` is persisted monotonically, so
/// bounded backward corrections cannot extend or resurrect expired share grants.
pub const MAX_BACKWARD_CORRECTION_S: u64 = 3_600;

pub(super) type ClockSetter = Box<dyn FnMut(i64) -> Result<(), String>>;

/// Cohesive RTC, NTP/GPS trusted-time, and hwclock state owned by [`Service`].
pub(super) struct RtcClockState {
    /// Pending retained-clock request: token and the reply deadline.
    pub(super) pending: Option<u64>,
    pub(super) deadline_ms: u64,
    /// Incremented by every request and by re-init, so a request whose write
    /// failed or whose reply belongs to a previous session is never accepted.
    pub(super) generation: u64,
    /// A nonce forced by a test; production draws a random token.
    pub(super) token: Option<u64>,
    /// The wall clock, injectable so plausibility is testable.
    pub(super) epoch_source: Box<dyn Fn() -> i64>,
    /// NTP trust probe (`chronyc tracking` on target), injectable in tests so
    /// host `chronyd` state never leaks into virtual-clock tests.
    pub(super) ntp_probe: Box<dyn FnMut() -> bool>,
    /// How the wall clock is moved; unprivileged tests record instead.
    pub(super) clock_setter: Option<ClockSetter>,
    /// Last GPS confirmation and NTP trust seen by the trusted-time monitor.
    pub(super) last_gps_sync: Option<String>,
    pub(super) last_ntp_trusted: bool,
    /// Virtual-clock timestamp of the most recent NTP-driven nRF RTC seed,
    /// used to periodically refresh the nRF clock against 32.768 kHz drift.
    pub(super) last_ntp_seed_ms: Option<u64>,
    /// When the trusted-time monitor next samples its sources.
    pub(super) trusted_time_next_ms: Option<u64>,
    /// Persistent synthetic clock stamp updated on trusted time sync.
    pub(super) hwclock_stamp: PathBuf,
}

impl RtcClockState {
    pub(super) fn new() -> Self {
        Self {
            pending: None,
            deadline_ms: 0,
            generation: 0,
            token: None,
            epoch_source: Box::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0)
            }),
            ntp_probe: Box::new(ntp_trusted),
            clock_setter: None,
            last_gps_sync: None,
            last_ntp_trusted: false,
            last_ntp_seed_ms: None,
            trusted_time_next_ms: None,
            hwclock_stamp: PathBuf::from(DEFAULT_HWCLOCK_STAMP),
        }
    }
}

impl Service {
    /// `invalidateNRFTimeRequest`: discard any request from a previous UART
    /// session before a new init sequence starts.
    pub(super) fn invalidate_rtc_request(&mut self) {
        self.rtc.generation = self.rtc.generation.wrapping_add(1);
        self.rtc.pending = None;
        self.rtc.deadline_ms = 0;
        self.rtc.token = None;
    }

    /// Ask the nRF for its retained clock: one map carrying the valueless get
    /// key and a fresh random token.
    pub fn request_rtc(&mut self, link: &mut dyn NrfLink) {
        self.rtc.generation = self.rtc.generation.wrapping_add(1);
        let generation = self.rtc.generation;
        let token = self.rtc.token.unwrap_or_else(new_rtc_token);
        self.rtc.pending = Some(token);
        self.rtc.deadline_ms = self.lifecycle.now_ms + RTC_RESPONSE_WINDOW_MS;
        let payload = cbor::encode_entries(
            T_RTC,
            &[(S_RTC_GET, Value::Null), (S_RTC_TOKEN, Value::U64(token))],
        );
        let sent = usock::try_encode_frame(T_RTC as u8, &payload)
            .map_err(|e| e.to_string())
            .and_then(|frame| link.write(&frame).map_err(|e| e.to_string()));
        if let Err(e) = sent {
            // A newer request (or a re-init) owns the state now.
            if self.rtc.generation == generation {
                self.rtc.pending = None;
            }
            log::warn!("retained-clock request failed: {e}");
        }
    }

    /// The response window elapsed: drop the pending request.
    pub fn expire_rtc_request(&mut self) {
        if self.rtc.pending.is_some() && self.lifecycle.now_ms >= self.rtc.deadline_ms {
            self.rtc.pending = None;
            log::info!("retained clock unavailable: no response");
        }
    }

    /// Copy a trusted wall clock to the retained clock and advance the on-disk
    /// synthetic clock stamp. Rejected when the clock is implausible, so a
    /// bogus reading never reaches the nRF or `/data/scootie/hwclock`.
    pub fn seed_trusted_clock(&mut self, epoch: i64, source: &str, link: &mut dyn NrfLink) -> bool {
        if !self.rtc_plausible(epoch) {
            log::warn!("retained-clock seed rejected: clock is implausible");
            return false;
        }
        if let Err(e) = self.w_u64_epoch(link, T_RTC, S_RTC_SET, epoch) {
            log::warn!("retained-clock seed failed: {e}");
            return false;
        }
        self.persist_hwclock(epoch);
        log::info!("seeded the retained clock from {source}: {epoch}");
        true
    }

    /// Seed on a new GPS confirmation, on an NTP trust transition, or
    /// periodically (`TRUSTED_TIME_RESEED_MS`) while NTP remains trusted so
    /// 32.768 kHz crystal drift in the nRF is bounded on long uptimes.
    pub fn sync_trusted_time(
        &mut self,
        gps_sync: Option<&str>,
        ntp_trusted: bool,
        link: &mut dyn NrfLink,
    ) {
        if let Some(sync) = gps_sync.filter(|s| !s.is_empty()) {
            if self.rtc.last_gps_sync.as_deref() != Some(sync) {
                if self.seed_trusted_clock((self.rtc.epoch_source)(), "GPS-confirmed clock", link) {
                    self.rtc.last_gps_sync = Some(sync.to_string());
                }
                self.rtc.last_ntp_trusted = ntp_trusted;
                if ntp_trusted {
                    self.rtc.last_ntp_seed_ms = Some(self.lifecycle.now_ms);
                } else {
                    self.rtc.last_ntp_seed_ms = None;
                }
                return;
            }
        }
        if ntp_trusted {
            let reseed_due = !self.rtc.last_ntp_trusted
                || self.rtc.last_ntp_seed_ms.is_none_or(|last| {
                    self.lifecycle.now_ms.saturating_sub(last) >= TRUSTED_TIME_RESEED_MS
                });
            if reseed_due {
                let seeded =
                    self.seed_trusted_clock((self.rtc.epoch_source)(), "NTP-confirmed clock", link);
                self.rtc.last_ntp_trusted = seeded;
                if seeded {
                    self.rtc.last_ntp_seed_ms = Some(self.lifecycle.now_ms);
                }
                return;
            }
        } else {
            self.rtc.last_ntp_seed_ms = None;
        }
        self.rtc.last_ntp_trusted = ntp_trusted;
    }

    /// An explicit phone-supplied timestamp: set the system clock, then seed
    /// the retained clock from the same value.
    pub fn set_system_time(
        &mut self,
        timestamp: &str,
        link: &mut dyn NrfLink,
    ) -> Result<(), String> {
        self.set_system_time_epoch(timestamp, link).map(|_| ())
    }

    pub(super) fn set_system_time_epoch(
        &mut self,
        timestamp: &str,
        link: &mut dyn NrfLink,
    ) -> Result<(i64, bool), String> {
        let trimmed = timestamp.trim();
        let epoch = trimmed
            .parse::<i64>()
            .map_err(|e| format!("invalid timestamp {trimmed:?}: {e}"))?;
        let now = (self.rtc.epoch_source)();
        let holdover_limit = rtc_holdover_limit(now.max(RTC_PLAUSIBLE_FROM));
        if epoch < RTC_PLAUSIBLE_FROM || epoch > holdover_limit {
            return Err(format!("implausible timestamp {epoch}"));
        }
        if now >= RTC_PLAUSIBLE_FROM && epoch < now {
            let rollback = now.saturating_sub(epoch) as u64;
            if rollback > MAX_BACKWARD_CORRECTION_S {
                return Err(format!(
                    "refusing backward time jump of {rollback}s from {now} to {epoch} (max {MAX_BACKWARD_CORRECTION_S}s)"
                ));
            }
        }
        // Latch the pre-correction effective wall time into the monotonic grant
        // clock and grant store so a bounded backward correction never extends
        // or resurrects an expired share grant.
        let pre_s = self.effective_grant_now_s();
        self.phone.shares.observe_time(pre_s);
        self.set_clock(epoch)?;
        let post_s = self.effective_grant_now_s();
        self.phone.shares.observe_time(post_s);
        let seeded = self.seed_trusted_clock(epoch, "explicit Bluetooth time", link);
        Ok((epoch, seeded))
    }

    /// Advance the on-disk synthetic clock stamp (`/data/scootie/hwclock`) so
    /// even a sudden power loss + CB battery pull keeps a recent floor.
    fn persist_hwclock(&self, epoch: i64) {
        if let Err(e) = persist_hwclock_stamp(&self.rtc.hwclock_stamp, epoch) {
            log::warn!(
                "updating hwclock stamp {} failed: {e}",
                self.rtc.hwclock_stamp.display()
            );
        }
    }

    pub(super) fn publish_clock_sync(bus: &mut Client, source: &str, epoch: i64) {
        let stamp = crate::calendar::format_rfc3339_utc(epoch);
        let fields = [
            ("source".to_string(), Val::Text(source.to_string())),
            ("synced-at".to_string(), Val::Text(stamp.clone())),
            ("updated".to_string(), Val::Text(stamp)),
        ];
        if let Err(e) = bus.state_push(StateKey::Clock, &fields) {
            log::warn!("clock sync publish ({source}) failed: {e}");
        }
    }

    /// `gpsClockSync`: the `clock.synced-at` stamp while modem-service reports
    /// `source == "gps"`. Any other source (or a missing stamp) is not a
    /// confirmation and never seeds the retained clock.
    fn gps_clock_sync(&self, bus: &mut Client) -> Option<String> {
        let hash = self.read_state(bus, StateKey::Clock).ok()?;
        if hash.get("source").map(|v| v.to_string()).as_deref() != Some("gps") {
            return None;
        }
        match hash.get("synced-at").map(|v| v.to_string()) {
            Some(stamp) if !stamp.is_empty() => Some(stamp),
            _ => None,
        }
    }

    /// `StartTrustedTimeMonitor`'s cadence: a 5 s initial delay, then one
    /// source sample every 5 minutes, feeding the already-seeded transition
    /// rules in [`Service::sync_trusted_time`].
    pub(super) fn poll_trusted_time(&mut self, bus: &mut Client, link: &mut dyn NrfLink) {
        let Some(mut next) = self.rtc.trusted_time_next_ms else {
            return;
        };
        if self.lifecycle.now_ms < next {
            return;
        }
        while self.lifecycle.now_ms >= next {
            let now_s = self.effective_grant_now_s();
            self.phone.shares.observe_time(now_s);
            let gps_sync = self.gps_clock_sync(bus);
            let ntp_ok = (self.rtc.ntp_probe)();
            self.sync_trusted_time(gps_sync.as_deref(), ntp_ok, link);
            next = next.saturating_add(TRUSTED_TIME_POLL_MS);
        }
        self.rtc.trusted_time_next_ms = Some(next);
    }

    /// Retained-clock reply: exactly `{0xA0C0: {0xA0C1: epoch, 0xA0C3: token}}`.
    /// Anything unsolicited, duplicate, stale or out of window is ignored.
    pub(super) fn h_rtc(&mut self, entries: &[cbor::Entry], bus: &mut Client) {
        if entries.len() != 2 {
            log::debug!("ignored malformed retained-clock reply");
            return;
        }
        let value = entries
            .iter()
            .find(|e| e.subtype == T_RTC + S_RTC_GET)
            .map(|e| &e.value);
        let token = entries
            .iter()
            .find(|e| e.subtype == T_RTC + S_RTC_TOKEN)
            .and_then(|e| e.value.as_u64());
        let (Some(value), Some(token)) = (value, token) else {
            log::debug!("ignored malformed retained-clock reply");
            return;
        };
        let Some(pending) = self.rtc.pending else {
            log::debug!("ignored unsolicited retained-clock reply");
            return;
        };
        if pending != token {
            log::debug!("ignored stale or duplicate retained-clock reply");
            return;
        }
        if self.lifecycle.now_ms > self.rtc.deadline_ms {
            self.rtc.pending = None;
            return;
        }
        self.rtc.pending = None;

        let Some(epoch) = value.as_i64() else {
            log::warn!("retained clock rejected: invalid state");
            return;
        };
        let now = (self.rtc.epoch_source)();
        if !self.rtc_plausible(epoch) {
            log::warn!("retained clock rejected: implausible epoch {epoch}");
            return;
        }
        let clock_already_gps = self
            .read_state(bus, StateKey::Clock)
            .ok()
            .and_then(|h| h.get("source").map(|v| v.to_string()))
            .as_deref()
            == Some("gps");
        if epoch <= now {
            log::info!("retained clock not applied: system clock is current");
            if !clock_already_gps && now.saturating_sub(epoch) <= 60 {
                Self::publish_clock_sync(bus, "nrf-rtc", now);
            }
            return;
        }
        match self.set_clock(epoch) {
            Ok(()) => {
                log::info!("system clock restored from retained clock: {now} -> {epoch}");
                self.persist_hwclock(epoch);
                if !clock_already_gps {
                    Self::publish_clock_sync(bus, "nrf-rtc", epoch);
                }
            }
            Err(e) => log::error!("retained clock restoration failed: {e}"),
        }
    }

    fn rtc_plausible(&self, epoch: i64) -> bool {
        let base = (self.rtc.epoch_source)().max(RTC_PLAUSIBLE_FROM);
        epoch >= RTC_PLAUSIBLE_FROM && epoch <= rtc_holdover_limit(base)
    }

    fn set_clock(&mut self, epoch: i64) -> Result<(), String> {
        match &mut self.rtc.clock_setter {
            Some(setter) => setter(epoch),
            None => set_system_clock(epoch),
        }
    }
}

/// Retained-clock values further ahead than this are corruption, not a long
/// parking interval. The bound is five calendar years ahead, so it moves with
/// leap days instead of assuming 365 days.
fn rtc_holdover_limit(now: i64) -> i64 {
    crate::calendar::add_years(now, RTC_MAX_HOLDOVER_YEARS as i64)
}

/// `chronyc tracking` is bounded: a wedged client must not stall the run loop.
pub const NTP_QUERY_TIMEOUT_MS: u64 = 2_000;

/// `chronyc tracking`: the clock is trusted only on `Leap status: Normal`
/// with a real reference (no loopback / `7F` / unspecified pseudo-reference).
fn ntp_trusted() -> bool {
    ntp_trusted_with("chronyc", Duration::from_millis(NTP_QUERY_TIMEOUT_MS))
}

/// Run `<program> tracking` with a hard deadline and parse its output.
#[doc(hidden)]
pub fn ntp_trusted_with(program: &str, timeout: Duration) -> bool {
    match run_chrony_tracking(program, timeout) {
        Ok(stdout) => {
            let (ref_id, leap) = parse_ntp_tracking(&stdout);
            leap == "Normal" && !pseudo_ntp_reference(&ref_id)
        }
        Err(e) => {
            log::debug!("{e}");
            false
        }
    }
}

/// The `Reference ID` and `Leap status` lines of `chronyc tracking`.
#[doc(hidden)]
pub fn parse_ntp_tracking(out: &str) -> (String, String) {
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

/// `pseudoNTPReference`: an empty, loopback, unspecified, or `7F`-prefixed
/// reference says the clock is not synchronised to a real server.
#[doc(hidden)]
pub fn pseudo_ntp_reference(ref_id: &str) -> bool {
    let ref_id = ref_id.trim();
    if ref_id.is_empty() {
        return true;
    }
    let ip: Option<[u8; 4]> = if ref_id.contains('.') {
        parse_ipv4(ref_id)
    } else if ref_id.len() <= 8 {
        u32::from_str_radix(ref_id, 16)
            .ok()
            .map(|v| v.to_be_bytes())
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

fn run_chrony_tracking(program: &str, timeout: Duration) -> Result<String, String> {
    let mut child = Command::new(program)
        .arg("tracking")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawning {program} tracking: {e}"))?;

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "{program} tracking timed out after {} ms",
                        timeout.as_millis()
                    ));
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{program} tracking wait failed: {e}"));
            }
        }
    };

    if !status.success() {
        return Err(format!("{program} tracking exited with {status}"));
    }

    let mut buf = Vec::new();
    if let Some(mut stdout) = child.stdout.take() {
        stdout
            .read_to_end(&mut buf)
            .map_err(|e| format!("reading {program} tracking stdout: {e}"))?;
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// A fresh non-zero request token; zero is reserved for "no request".
fn new_rtc_token() -> u64 {
    use std::io::Read;
    let mut raw = [0u8; 8];
    let token = std::fs::File::open("/dev/urandom")
        .ok()
        .and_then(|mut f| f.read_exact(&mut raw).ok().map(|_| u64::from_le_bytes(raw)));
    match token {
        Some(0) | None => std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1)
            .max(1),
        Some(token) => token,
    }
}

fn set_system_clock(epoch: i64) -> Result<(), String> {
    let ts = libc::timespec {
        tv_sec: epoch as libc::time_t,
        tv_nsec: 0,
    };
    // SAFETY: CLOCK_REALTIME with a fully initialised timespec.
    if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}

/// Read `/data/scootie/hwclock` (epoch seconds), returning `None` if absent or malformed.
pub(super) fn read_hwclock_stamp(path: &Path) -> Option<u64> {
    let text = std::fs::read_to_string(path).ok()?;
    let secs = text.trim().parse::<u64>().ok()?;
    (secs > 0).then_some(secs)
}

/// Atomically advance the on-disk synthetic clock stamp (`/data/scootie/hwclock`)
/// when its parent directory exists and `epoch` is strictly newer than any
/// previously persisted value. Matches `/usr/bin/scootie-hwclock save`.
fn persist_hwclock_stamp(path: &Path, epoch: i64) -> Result<(), String> {
    if epoch <= 0 {
        return Ok(());
    }
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if !parent.is_dir() {
        return Ok(());
    }
    if let Ok(existing) = std::fs::read_to_string(path) {
        if let Ok(prev) = existing.trim().parse::<i64>() {
            if epoch <= prev {
                return Ok(());
            }
        }
    }
    let tmp = parent.join(format!(".hwclock.{}.{}.tmp", std::process::id(), epoch));
    std::fs::write(&tmp, format!("{epoch}\n")).map_err(|e| e.to_string())?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pseudo_ntp_reference_rejects_lowercase_7f_and_unspecified_refs() {
        for pseudo in [
            "",
            "   ",
            "127.0.0.1",
            "127.127.1.1",
            "0.0.0.0",
            "7F7F0101",
            "7f7f0101",
            "7f000001",
            "00000000",
        ] {
            assert!(
                pseudo_ntp_reference(pseudo),
                "expected {pseudo:?} to be rejected as pseudo reference"
            );
        }
        for real in ["C0A80001", "c0a80001", "192.168.1.1", "ntp.example"] {
            assert!(
                !pseudo_ntp_reference(real),
                "expected {real:?} to be accepted as real reference"
            );
        }
    }
}
