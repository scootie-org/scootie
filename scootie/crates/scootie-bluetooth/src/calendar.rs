//! UTC calendar arithmetic, matching Go's `time` package.

/// Go `Time.AddDate(years, 0, 0)` for a UTC epoch.
///
/// Calendar years, not `365 * years` days, and the result is normalized like
/// `time.Date`: 2024-02-29 plus five years is 2029-03-01, because 2029 has no
/// Feb 29. The time of day is preserved.
pub(crate) fn add_years(epoch: i64, years: i64) -> i64 {
    let day = epoch.div_euclid(86_400);
    let secs = epoch.rem_euclid(86_400);
    let (year, month, dom) = civil_from_days(day);
    // A month's first day plus `dom - 1` lets an out-of-range day roll into the
    // next month exactly as `time.Date` does.
    (days_from_civil(year + years, month, 1) + dom - 1) * 86_400 + secs
}

/// Howard Hinnant's days-since-1970-to-civil-date conversion.
pub(crate) fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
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

/// Howard Hinnant's civil-date-to-days-since-1970 conversion; `month` is 1-12.
pub(crate) fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Format a UTC epoch second as `YYYY-MM-DDTHH:MM:SSZ` (RFC 3339).
pub(crate) fn format_rfc3339_utc(epoch: i64) -> String {
    let day = epoch.div_euclid(86_400);
    let rem = epoch.rem_euclid(86_400);
    let (year, month, dom) = civil_from_days(day);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    format!("{year:04}-{month:02}-{dom:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
#[path = "../tests/unit/calendar.rs"]
mod tests;
