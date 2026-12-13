//! GPS time: rollover correction, the chrony seam, and RFC3339 formatting.
//!
//! SIMCom GPS firmware with a stale week-number epoch reports timestamps
//! ~19.6 years in the past (April 2026 → April 2006). A timestamp before
//! [`MIN_VALID_GPS_MS`] is advanced by whole 1024-week rollover periods until
//! it lands in the current epoch. The corrected value is then checked again
//! before it reaches the clock setter: nothing before the current epoch is ever
//! handed to chrony, so a stray bad TPV can never roll a working system clock
//! back two decades.
//!
//! All formatting is UTC. The image has no local timezone and no RTC-backed
//! wall clock of its own, so `chronyc settime` receives the same civil time the
//! fix reported.

use super::GpsError;

/// The start of the current GPS week-number rollover epoch (2019-04-07 UTC).
pub const MIN_VALID_GPS_MS: i64 = 1_554_595_200_000;
/// One GPS week-number rollover period: 1024 weeks.
pub const WEEK_ROLLOVER_MS: i64 = 619_315_200_000;

/// The system-clock seam. The real implementation feeds `chronyc settime`
/// ([`ChronySetter`]); tests script acceptance and failure.
pub trait ClockSetter {
    fn set_system_time(&mut self, unix_ms: i64) -> Result<(), GpsError>;
}

/// Why the clock was (or was not) set. The service maps `Set` to
/// `gps.active=true`; every other outcome leaves it false.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetOutcome {
    Set,
    /// The timestamp was before the current rollover epoch; nothing was called.
    Refused,
    Failed(GpsError),
}

/// Advance `ms` by whole rollover periods until it is in the current epoch.
/// Returns the (possibly unchanged) value and whether a correction was applied.
pub fn correct_week_rollover(ms: i64) -> (i64, bool) {
    let mut corrected = ms;
    while corrected < MIN_VALID_GPS_MS {
        corrected += WEEK_ROLLOVER_MS;
    }
    (corrected, corrected != ms)
}

/// The pre-epoch gate: `Some(ms)` only for a timestamp inside the current
/// rollover epoch.
pub fn settable_time(ms: i64) -> Option<i64> {
    (ms >= MIN_VALID_GPS_MS).then_some(ms)
}

/// Feed one already rollover-corrected sample to the clock setter. A sample
/// before the current epoch is refused without calling the setter.
pub fn set_clock(setter: &mut dyn ClockSetter, gps_ms: i64) -> SetOutcome {
    let Some(ms) = settable_time(gps_ms) else {
        return SetOutcome::Refused;
    };
    match setter.set_system_time(ms) {
        Ok(()) => SetOutcome::Set,
        Err(e) => SetOutcome::Failed(e),
    }
}

/// `chronyc settime` argument: `DD Mon YYYY HH:MM:SS` (UTC).
pub fn chronyc_time(unix_ms: i64) -> String {
    let secs = unix_ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, mo, d) = civil_from_days(days);
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let mon = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ][(mo - 1) as usize];
    format!("{d:02} {mon} {y:04} {h:02}:{mi:02}:{s:02}")
}

/// The on-target clock setter: one `chronyc settime` invocation. Whether chrony
/// accepts that sample is hardware-unverifiable on the target.
#[derive(Debug, Clone, Copy)]
pub struct ChronySetter {
    pub program: &'static str,
}

impl Default for ChronySetter {
    fn default() -> ChronySetter {
        ChronySetter { program: "chronyc" }
    }
}

impl ClockSetter for ChronySetter {
    fn set_system_time(&mut self, unix_ms: i64) -> Result<(), GpsError> {
        let out = std::process::Command::new(self.program)
            .arg("settime")
            .arg(chronyc_time(unix_ms))
            .output()
            .map_err(|e| GpsError::Clock(format!("chronyc spawn: {e}")))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(GpsError::Clock(format!(
                "chronyc settime: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    }
}

/// RFC3339 UTC with milliseconds — the timestamp form the `gps` hash and the
/// `gps:tpv` snapshot carry.
pub fn rfc3339(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, mo, d) = civil_from_days(days);
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{millis:03}Z")
}

/// RFC3339 UTC at whole seconds — the form `clock.synced-at`/`updated` carry.
pub fn rfc3339_seconds(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, mo, d) = civil_from_days(days);
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// Parse the gpsd TPV `time` field: `YYYY-MM-DDTHH:MM:SS[.fraction]Z`.
pub fn parse_rfc3339(s: &str) -> Option<i64> {
    let s = s.strip_suffix('Z')?;
    let (date, time) = s.split_once('T')?;
    let mut dparts = date.split('-');
    let y: i64 = dparts.next()?.parse().ok()?;
    let mo: i64 = dparts.next()?.parse().ok()?;
    let d: i64 = dparts.next()?.parse().ok()?;
    if dparts.next().is_some() || !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    let (hms, frac) = match time.split_once('.') {
        Some((hms, frac)) => (hms, Some(frac)),
        None => (time, None),
    };
    let mut tparts = hms.split(':');
    let h: i64 = tparts.next()?.parse().ok()?;
    let mi: i64 = tparts.next()?.parse().ok()?;
    let sec: i64 = tparts.next()?.parse().ok()?;
    if tparts.next().is_some() || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    let millis = match frac {
        None => 0,
        Some(f) => {
            if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let mut digits = f.to_string();
            digits.truncate(3);
            while digits.len() < 3 {
                digits.push('0');
            }
            digits.parse().ok()?
        }
    };
    Some((days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + sec) * 1000 + millis)
}

/// Days since the Unix epoch → (year, month, day). Hinnant's civil algorithm.
pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// (year, month, day) → days since the Unix epoch.
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
#[path = "../../tests/unit/gps/clock.rs"]
mod tests;
