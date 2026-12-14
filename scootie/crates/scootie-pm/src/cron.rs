//! A minimal 5-field cron parser (`minute hour dom month dow`) for
//! `pm.scheduled-hibernate-cron`, supporting wildcards, steps (`*/5`), ranges,
//! and comma-separated lists.
//!
//! `next_after_in` jumps directly across matching months, days, hours, and
//! minutes (bounded to an 8-year leap-year cycle) in the requested [`TimeZone`]
//! (local time on the board, or UTC / fixed offset in deterministic tests).

/// Timezone used to interpret cron fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeZone {
    /// System local timezone (`localtime_r` / `mktime`, honoring `/etc/localtime` and `TZ`).
    Local,
    /// Coordinated Universal Time.
    Utc,
    /// Fixed offset east of UTC in seconds (e.g. `+3600` for CET).
    FixedOffsetSecs(i32),
}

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

    fn first(&self) -> u32 {
        self.values[0]
    }

    fn next_ge(&self, v: u32) -> Option<u32> {
        let idx = self.values.partition_point(|&x| x < v);
        self.values.get(idx).copied()
    }
}

fn max_days_in_month(month: u32) -> u32 {
    match month {
        2 => 29,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn has_possible_dom_month(dom: &Field, month: &Field) -> bool {
    month
        .values
        .iter()
        .any(|&m| dom.values.iter().any(|&d| d <= max_days_in_month(m)))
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
        let minutes = parse_field(fields[0], 0, 59)?;
        let hours = parse_field(fields[1], 0, 23)?;
        let dom = parse_field(fields[2], 1, 31)?;
        let month = parse_field(fields[3], 1, 12)?;
        let dow = parse_dow(fields[4])?;
        if dow.wildcard && !has_possible_dom_month(&dom, &month) {
            return Err(CronError(
                "impossible day-of-month/month combination".into(),
            ));
        }
        Ok(Cron {
            minutes,
            hours,
            dom,
            month,
            dow,
        })
    }

    fn next_matching_day(&self, year: i64, month: u32, start_day: u32) -> Option<u32> {
        let dim = days_in_month(year, month);
        if start_day > dim {
            return None;
        }
        let next_dom = || self.dom.next_ge(start_day).filter(|&d| d <= dim);
        let next_dow = || {
            let cur_dow = dow_from_ymd(year, month, start_day);
            let delta = match self.dow.next_ge(cur_dow) {
                Some(w) => w - cur_dow,
                None => 7 - cur_dow + self.dow.first(),
            };
            let cand = start_day + delta;
            (cand <= dim).then_some(cand)
        };
        if self.dow.wildcard {
            next_dom()
        } else if self.dom.wildcard {
            next_dow()
        } else {
            match (next_dom(), next_dow()) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            }
        }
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

    /// The first matching minute strictly after `after_ms` in UTC.
    pub fn next_after(&self, after_ms: i64) -> Option<i64> {
        self.next_after_in(after_ms, TimeZone::Utc)
    }

    /// The first matching minute strictly after `after_ms` in `tz`, jumping
    /// directly across fields within an 8-year leap-year cycle.
    pub fn next_after_in(&self, after_ms: i64, tz: TimeZone) -> Option<i64> {
        let start = floor_minute(after_ms).checked_add(60_000)?;
        let (mut year, mut month, mut day, mut hour, mut minute, _) = civil_ymd_in(start, tz);
        let max_year = year.saturating_add(8);

        while year <= max_year {
            match self.month.next_ge(month) {
                Some(m) if m == month => {}
                Some(m) => {
                    month = m;
                    day = 1;
                    hour = self.hours.first();
                    minute = self.minutes.first();
                }
                None => {
                    year = year.checked_add(1)?;
                    month = self.month.first();
                    day = 1;
                    hour = self.hours.first();
                    minute = self.minutes.first();
                    continue;
                }
            }

            let dim = days_in_month(year, month);
            match self.next_matching_day(year, month, day) {
                Some(d) if d == day => {}
                Some(d) => {
                    day = d;
                    hour = self.hours.first();
                    minute = self.minutes.first();
                }
                None => {
                    month += 1;
                    day = 1;
                    hour = self.hours.first();
                    minute = self.minutes.first();
                    if month > 12 {
                        year = year.checked_add(1)?;
                        month = self.month.first();
                    }
                    continue;
                }
            }

            match self.hours.next_ge(hour) {
                Some(h) if h == hour => {}
                Some(h) => {
                    hour = h;
                    minute = self.minutes.first();
                }
                None => {
                    day += 1;
                    hour = self.hours.first();
                    minute = self.minutes.first();
                    if day > dim {
                        month += 1;
                        day = 1;
                        if month > 12 {
                            year = year.checked_add(1)?;
                            month = self.month.first();
                        }
                    }
                    continue;
                }
            }

            match self.minutes.next_ge(minute) {
                Some(m) => {
                    if let Some(ts) = civil_to_epoch_ms(year, month, day, hour, m, tz, start) {
                        if ts >= start {
                            return Some(ts);
                        }
                    }
                    minute = m + 1;
                    if minute > 59 {
                        hour += 1;
                        minute = self.minutes.first();
                        if hour > 23 {
                            hour = self.hours.first();
                            day += 1;
                            if day > dim {
                                month += 1;
                                day = 1;
                                if month > 12 {
                                    year = year.checked_add(1)?;
                                    month = self.month.first();
                                }
                            }
                        }
                    }
                }
                None => {
                    hour += 1;
                    minute = self.minutes.first();
                    if hour > 23 {
                        hour = self.hours.first();
                        day += 1;
                        if day > dim {
                            month += 1;
                            day = 1;
                            if month > 12 {
                                year = year.checked_add(1)?;
                                month = self.month.first();
                            }
                        }
                    }
                }
            }
        }
        None
    }

    /// The latest matching minute at or before `at_ms` in UTC, no older than
    /// `at_ms - lookback_ms`.
    pub fn previous_before(&self, at_ms: i64, lookback_ms: i64) -> Option<i64> {
        self.previous_before_in(at_ms, lookback_ms, TimeZone::Utc)
    }

    /// The latest matching minute at or before `at_ms` in `tz`, no older than
    /// `at_ms - lookback_ms`. Returns `None` when nothing matches in the window.
    pub fn previous_before_in(&self, at_ms: i64, lookback_ms: i64, tz: TimeZone) -> Option<i64> {
        let mut t = floor_minute(at_ms);
        let floor = at_ms - lookback_ms;
        while t >= floor {
            let (_, month, dom, hour, min, dow) = civil_ymd_in(t, tz);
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

fn civil_ymd_in(ms: i64, tz: TimeZone) -> (i64, u32, u32, u32, u32, u32) {
    match tz {
        TimeZone::Utc => civil_ymd(ms),
        TimeZone::FixedOffsetSecs(offset) => {
            let shifted = ms.saturating_add(i64::from(offset) * 1_000);
            civil_ymd(shifted)
        }
        TimeZone::Local => local_civil_ymd(ms),
    }
}

fn local_civil_ymd(ms: i64) -> (i64, u32, u32, u32, u32, u32) {
    let secs = ms.div_euclid(1_000);
    #[allow(clippy::unnecessary_cast)]
    let representable = (libc::time_t::MIN as i64..=libc::time_t::MAX as i64).contains(&secs);
    if representable {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let secs = secs as libc::time_t;
        if !unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
            return (
                i64::from(tm.tm_year) + 1900,
                (tm.tm_mon + 1) as u32,
                tm.tm_mday as u32,
                tm.tm_hour as u32,
                tm.tm_min as u32,
                tm.tm_wday as u32,
            );
        }
    }
    civil_ymd(ms)
}

fn mktime_candidate(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    isdst: libc::c_int,
) -> Option<i64> {
    let tm_year = i32::try_from(year.checked_sub(1900)?).ok()?;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = tm_year;
    tm.tm_mon = (month as i32) - 1;
    tm.tm_mday = day as i32;
    tm.tm_hour = hour as i32;
    tm.tm_min = minute as i32;
    tm.tm_sec = 0;
    tm.tm_isdst = isdst;
    let secs = unsafe { libc::mktime(&mut tm) };
    if secs == -1 {
        return None;
    }
    #[allow(clippy::unnecessary_cast)]
    (secs as i64).checked_mul(1_000)
}

fn civil_to_epoch_ms(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    tz: TimeZone,
    min_ms: i64,
) -> Option<i64> {
    match tz {
        TimeZone::Utc => utc_ms(year, month, day, hour, minute),
        TimeZone::FixedOffsetSecs(offset) => {
            utc_ms(year, month, day, hour, minute)?.checked_sub(i64::from(offset) * 1_000)
        }
        TimeZone::Local => {
            // Check DST-on and standard-time interpretations so fall-back
            // repeated hours resolve cleanly to the earliest instant >= min_ms.
            let mut best: Option<i64> = None;
            for isdst in [1, 0] {
                if let Some(ms) = mktime_candidate(year, month, day, hour, minute, isdst) {
                    let (y, mo, d, h, mi, _) = local_civil_ymd(ms);
                    if (y, mo, d, h, mi) == (year, month, day, hour, minute) && ms >= min_ms {
                        best = Some(best.map_or(ms, |b| b.min(ms)));
                    }
                }
            }
            if best.is_some() {
                return best;
            }
            // Spring-forward gap (non-existent local time): let mktime normalize.
            if let Some(ms) = mktime_candidate(year, month, day, hour, minute, -1) {
                return Some(ms);
            }
            utc_ms(year, month, day, hour, minute)
        }
    }
}

/// Civil time from epoch milliseconds interpreted as UTC: (minute, hour, dom,
/// month, dow) with dow 0=Sunday. `gmtime_r` is UTC by definition and reads no
/// timezone database, so the result cannot depend on the host's `TZ`.
#[cfg(test)]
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
/// range: returns `(year, month, day, hour, minute, dow)` with `dow` 0=Sunday.
fn civil_ymd(ms: i64) -> (i64, u32, u32, u32, u32, u32) {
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
    let y = yoe + era * 400;
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d, hour, minute, dow)
}

/// Howard Hinnant's days_from_civil: inverse of `civil_ymd` for UTC epoch days.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let doy = (153 * if m > 2 { m - 3 } else { m + 9 } + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn dow_from_ymd(year: i64, month: u32, day: u32) -> u32 {
    (days_from_civil(year, month, day) + 4).rem_euclid(7) as u32
}

fn utc_ms(year: i64, month: u32, day: u32, hour: u32, minute: u32) -> Option<i64> {
    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3_600)?
        .checked_add(i64::from(minute) * 60)?;
    secs.checked_mul(1_000)
}

/// Howard Hinnant's civil_from_days over the full `i64` epoch-millisecond
/// range: the fallback for instants a 32-bit `time_t` cannot carry.
#[cfg(test)]
fn civil_arith(ms: i64) -> (u32, u32, u32, u32, u32) {
    let (_, m, d, hour, minute, dow) = civil_ymd(ms);
    (minute, hour, d, m, dow)
}

#[cfg(test)]
#[path = "../tests/unit/cron.rs"]
mod tests;
