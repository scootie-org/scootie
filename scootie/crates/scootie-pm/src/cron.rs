//! A minimal 5-field cron parser (`minute hour dom month dow`) for
//! `pm.scheduled-hibernate-cron`, supporting wildcards, steps (`*/5`), ranges,
//! and comma-separated lists.
//!
//! Match and `next_after` are computed by a bounded linear minute scan (up to
//! two years) on **wall** milliseconds.
//!
//! `next_after` walks the civil calendar via `gmtime_r`, so it needs no
//! timezone database and no locale: the input is epoch milliseconds interpreted
//! as UTC.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cron {
    minutes: Field,
    hours: Field,
    dom: Field,
    month: Field,
    dow: Field,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Field {
    /// Allowed values, ascending, deduplicated.
    values: Vec<u32>,
    wildcard: bool,
}

impl Field {
    fn matches(&self, v: u32) -> bool {
        self.values.binary_search(&v).is_ok()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct CronError(pub String);

impl std::fmt::Display for CronError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl Cron {
    pub fn parse(expr: &str) -> Result<Cron, CronError> {
        let fields: Vec<&str> = expr.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(CronError(format!(
                "expected 5 fields, got {}",
                fields.len()
            )));
        }
        Ok(Cron {
            minutes: parse_field(fields[0], 0, 59)?,
            hours: parse_field(fields[1], 0, 23)?,
            dom: parse_field(fields[2], 1, 31)?,
            month: parse_field(fields[3], 1, 12)?,
            dow: parse_dow(fields[4])?,
        })
    }

    fn matches_parts(&self, min: u32, hour: u32, dom: u32, month: u32, dow: u32) -> bool {
        let dom_matches = self.dom.matches(dom);
        let dow_matches = self.dow.matches(dow);
        // Standard cron day semantics: a wildcard leaves the other day field in
        // control; when both dom and dow are restricted they are ORed (e.g.
        // 15th OR Monday).
        let day_matches = if self.dom.wildcard || self.dow.wildcard {
            dom_matches && dow_matches
        } else {
            dom_matches || dow_matches
        };
        self.minutes.matches(min)
            && self.hours.matches(hour)
            && self.month.matches(month)
            && day_matches
    }

    /// The first matching minute strictly after `after_ms`.
    pub fn next_after(&self, after_ms: i64) -> Option<i64> {
        let mut t = floor_minute(after_ms) + 60_000;
        let limit = 2 * 366 * 24 * 60; // two years of minutes
        for _ in 0..limit {
            let (min, hour, dom, month, dow) = civil(t);
            if self.matches_parts(min, hour, dom, month, dow) {
                return Some(t);
            }
            t += 60_000;
        }
        None
    }

    /// The latest matching minute at or before `at_ms`, no older than
    /// `at_ms - lookback_ms`. Returns `None` when nothing matches in the window.
    pub fn previous_before(&self, at_ms: i64, lookback_ms: i64) -> Option<i64> {
        let mut t = floor_minute(at_ms);
        let floor = at_ms - lookback_ms;
        while t >= floor {
            let (min, hour, dom, month, dow) = civil(t);
            if self.matches_parts(min, hour, dom, month, dow) {
                return Some(t);
            }
            t -= 60_000;
        }
        None
    }
}

fn parse_dow(s: &str) -> Result<Field, CronError> {
    let mut f = parse_field(s, 0, 7)?;
    // Normalise 7 (Sunday) to 0.
    for v in f.values.iter_mut() {
        if *v == 7 {
            *v = 0;
        }
    }
    f.values.sort_unstable();
    f.values.dedup();
    Ok(f)
}

fn parse_field(s: &str, lo: u32, hi: u32) -> Result<Field, CronError> {
    let mut wildcard = false;
    let mut values: Vec<u32> = Vec::new();
    for part in s.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((r, st)) => {
                let step: u32 = st
                    .parse()
                    .map_err(|_| CronError(format!("bad step {st:?}")))?;
                if step == 0 {
                    return Err(CronError("zero step".into()));
                }
                (r, step)
            }
            None => (part, 1),
        };
        let (start, end) = if range == "*" {
            // Keep the wildcard flag for `*` / `*/1` and wildcards inside a
            // list, but clear it for restricted steps such as `*/2`.
            wildcard |= step == 1;
            (lo, hi)
        } else if let Some((a, b)) = range.split_once('-') {
            let a: u32 = a
                .parse()
                .map_err(|_| CronError(format!("bad range {range:?}")))?;
            let b: u32 = b
                .parse()
                .map_err(|_| CronError(format!("bad range {range:?}")))?;
            if a > b {
                return Err(CronError(format!("inverted range {range:?}")));
            }
            (a, b)
        } else {
            let v: u32 = range
                .parse()
                .map_err(|_| CronError(format!("bad value {range:?}")))?;
            (v, v)
        };
        if start < lo || end > hi {
            return Err(CronError(format!("value out of range in {part:?}")));
        }
        let mut v = start;
        while v <= end {
            values.push(v);
            v += step;
        }
    }
    if values.is_empty() {
        return Err(CronError(format!("empty field {s:?}")));
    }
    values.sort_unstable();
    values.dedup();
    Ok(Field { values, wildcard })
}

fn floor_minute(ms: i64) -> i64 {
    ms - ms.rem_euclid(60_000)
}

/// Civil time from epoch milliseconds interpreted as UTC: (minute, hour, dom,
/// month, dow) with dow 0=Sunday. `gmtime_r` is UTC by definition and reads no
/// timezone database, so the result cannot depend on the host's `TZ`.
fn civil(ms: i64) -> (u32, u32, u32, u32, u32) {
    let secs = ms.div_euclid(1_000);
    // `time_t`'s own range: a 64-bit target covers every `i64` second, while
    // the armv7 boards' 32-bit `time_t` stops at 2038-01-19. The casts are
    // redundant on the former and required on the latter.
    #[allow(clippy::unnecessary_cast)]
    let representable = (libc::time_t::MIN as i64..=libc::time_t::MAX as i64).contains(&secs);
    if representable {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let secs = secs as libc::time_t;
        // SAFETY: `tm` is a live, writable `struct tm`; `gmtime_r` writes only it.
        if !unsafe { libc::gmtime_r(&secs, &mut tm) }.is_null() {
            return (
                tm.tm_min as u32,
                tm.tm_hour as u32,
                tm.tm_mday as u32,
                (tm.tm_mon + 1) as u32,
                tm.tm_wday as u32,
            );
        }
    }
    // Not dead code: the armv7 boards have a 32-bit `time_t` (the distro sets
    // no `time64` feature), so `gmtime_r` cannot represent 2038-01-19 and later
    // and returns NULL. A schedule must keep matching a clock set that far
    // ahead rather than silently never firing, and both paths must agree
    // exactly (see `libc_civil_matches_the_arithmetic_calendar`).
    civil_arith(ms)
}

/// Howard Hinnant's civil_from_days over the full `i64` epoch-millisecond
/// range: the fallback for instants a 32-bit `time_t` cannot carry.
fn civil_arith(ms: i64) -> (u32, u32, u32, u32, u32) {
    let days = ms.div_euclid(86_400_000);
    let secs = ms.rem_euclid(86_400_000) / 1000;
    let hour = (secs / 3600) as u32;
    let minute = ((secs % 3600) / 60) as u32;
    // 1970-01-01 was a Thursday (dow 4).
    let dow = (days + 4).rem_euclid(7) as u32;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (minute, hour, d, m, dow)
}

#[cfg(test)]
#[path = "../tests/unit/cron.rs"]
mod tests;
