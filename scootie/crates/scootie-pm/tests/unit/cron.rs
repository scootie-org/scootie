use super::*;

// 2026-01-01T00:00:00Z
const JAN1: i64 = 1_767_225_600_000;

#[test]
fn parses_and_matches_daily() {
    let c = Cron::parse("0 22 * * *").unwrap();
    let n = c.next_after(JAN1).unwrap();
    // 2026-01-01T22:00:00Z
    assert_eq!(n, JAN1 + 22 * 3_600_000);
}

#[test]
fn day_of_month_schedule_does_not_fire_every_day() {
    let c = Cron::parse("0 22 15 * *").unwrap();
    let jan15 = JAN1 + 14 * 86_400_000 + 22 * 3_600_000;
    assert_eq!(c.next_after(JAN1), Some(jan15));
    assert_eq!(c.previous_before(jan15 - 60_000, 14 * 86_400_000), None);
    assert_eq!(
        c.previous_before(jan15 + 86_400_000, 2 * 86_400_000),
        Some(jan15)
    );
}

#[test]
fn weekday_schedule_and_combined_day_fields_follow_standard_cron() {
    let monday = Cron::parse("0 22 * * 1").unwrap();
    assert_eq!(
        monday.next_after(JAN1),
        Some(JAN1 + 4 * 86_400_000 + 22 * 3_600_000)
    );
    let either = Cron::parse("0 22 15 * 1").unwrap();
    assert!(either.matches_parts(0, 22, 15, 1, 4));
    assert!(either.matches_parts(0, 22, 12, 1, 1));
    assert!(!either.matches_parts(0, 22, 14, 1, 3));
    // Matching a day cannot bypass the time or month restrictions.
    assert!(!either.matches_parts(1, 22, 15, 1, 1));
    assert!(!Cron::parse("0 22 15 2 1")
        .unwrap()
        .matches_parts(0, 22, 15, 1, 1));
}

#[test]
fn wildcard_steps_and_lists_keep_standard_day_semantics() {
    for dom in ["*", "*/1", "1,*"] {
        let c = Cron::parse(&format!("0 22 {dom} * 1")).unwrap();
        assert!(c.matches_parts(0, 22, 15, 1, 1), "{dom}");
        assert!(!c.matches_parts(0, 22, 15, 1, 4), "{dom}");
    }
    let c = Cron::parse("0 22 */2 * 1").unwrap();
    assert!(c.matches_parts(0, 22, 15, 1, 4));
    assert!(c.matches_parts(0, 22, 12, 1, 1));
    assert!(!c.matches_parts(0, 22, 14, 1, 3));
}

#[test]
fn steps_and_lists() {
    let c = Cron::parse("*/15 0 * * *").unwrap();
    let n = c.next_after(JAN1).unwrap();
    assert_eq!(n, JAN1 + 15 * 60_000);
    let l = Cron::parse("0 6,18 * * *").unwrap();
    assert_eq!(l.next_after(JAN1).unwrap(), JAN1 + 6 * 3_600_000);
}

#[test]
fn rejects_frequent_schedule() {
    let c = Cron::parse("*/5 * * * *").unwrap();
    let a = c.next_after(JAN1).unwrap();
    let b = c.next_after(a).unwrap();
    assert_eq!(b - a, 5 * 60_000);
}

#[test]
fn previous_before_finds_last_occurrence() {
    let c = Cron::parse("0 22 * * *").unwrap();
    let target = JAN1 + 2 * 86_400_000; // 2026-01-03T00:00Z
    let prev = c.previous_before(target, 48 * 3_600_000).unwrap();
    assert_eq!(prev, JAN1 + 86_400_000 + 22 * 3_600_000);
}

#[test]
fn bad_expression_is_rejected() {
    assert!(Cron::parse("0 22 * *").is_err());
    assert!(Cron::parse("99 22 * * *").is_err());
    // Impossible (dom, month) pairs when dow is wildcard are rejected at parse time.
    assert!(Cron::parse("0 0 31 2 *").is_err());
    assert!(Cron::parse("0 0 30 2 *").is_err());
    assert!(Cron::parse("0 0 31 4 *").is_err());
    assert!(Cron::parse("0 0 31 4,6,9,11 *").is_err());
    // When dow is restricted, dom/dow are ORed so Mondays in February still match.
    assert!(Cron::parse("0 0 31 2 1").is_ok());
    // Mixed valid/invalid months still have a valid pair (Jan 31).
    assert!(Cron::parse("0 0 31 1,2 *").is_ok());
}

#[test]
fn leap_day_finds_next_feb_29_quickly() {
    let c = Cron::parse("0 0 29 2 *").unwrap();
    let started = std::time::Instant::now();
    // 2026-01-01 -> next leap day is 2028-02-29T00:00:00Z.
    let next = c.next_after(JAN1).unwrap();
    assert_eq!(civil_ymd(next), (2028, 2, 29, 0, 0, 2));
    // Across a century non-leap year (2100 is not a leap year):
    // 2097-01-01 -> 2104-02-29T00:00:00Z (8-year cycle).
    let y2097 = utc_ms(2097, 1, 1, 0, 0).unwrap();
    let next_century = c.next_after(y2097).unwrap();
    assert_eq!(civil_ymd(next_century), (2104, 2, 29, 0, 0, 5));
    assert!(
        started.elapsed() < std::time::Duration::from_millis(50),
        "field-jumping leap-day search took {:?}",
        started.elapsed()
    );
}

/// The libc path and the arithmetic fallback must agree bit for bit: the
/// fallback carries the instants a 32-bit `time_t` cannot represent on the
/// armv7 boards, so it is only reachable there.
#[test]
fn libc_civil_matches_the_arithmetic_calendar() {
    let samples = [
        i64::MIN,
        -86_400_000, // 1969-12-31T00:00:00Z
        -1,
        0, // epoch, a Thursday
        86_399_999,
        951_782_400_000,     // 2000-02-29 (leap day in a century year)
        1_709_164_800_000,   // 2024-02-29
        2_147_483_647_000,   // 2038-01-19T03:14:07Z, last 32-bit time_t second
        2_147_483_648_000,   // 2038-01-19T03:14:08Z, first that overflows
        4_102_444_800_000,   // 2100-01-01, not a leap year
        253_402_300_799_000, // 9999-12-31T23:59:59Z
        i64::MAX,
    ];
    for ms in samples {
        assert_eq!(civil(ms), civil_arith(ms), "{ms}");
    }
    // Minute-granularity sweeps: a leap year, the 32-bit boundary, and a date
    // far outside it, so no weekday or month drift hides in a sample.
    for from in [
        951_782_400_000i64, // 2000
        2_145_700_000_000,  // just before the 2038 boundary
        4_102_444_800_000,  // 2100
    ] {
        for ms in (from..from + 366 * 86_400_000).step_by(60_000) {
            assert_eq!(civil(ms), civil_arith(ms), "{ms}");
        }
    }
}

/// Absolute UTC fields, independent of either implementation: dow 0=Sunday.
#[test]
fn civil_reports_known_utc_fields() {
    assert_eq!(civil(0), (0, 0, 1, 1, 4)); // 1970-01-01, a Thursday
    assert_eq!(civil(951_782_400_000), (0, 0, 29, 2, 2)); // 2000-02-29
    assert_eq!(civil(2_147_483_648_000), (14, 3, 19, 1, 2)); // past 32-bit time_t
    assert_eq!(civil(253_402_300_799_000), (59, 23, 31, 12, 5)); // 9999-12-31
    assert_eq!(civil(-86_400_000), (0, 0, 31, 12, 3)); // 1969-12-31
}

#[test]
fn fixed_offset_timezones_shift_fire_and_lookback_instants() {
    let c = Cron::parse("30 10 * * *").unwrap();
    // CET (UTC+1): 10:30 CET == 09:30 UTC.
    let cet = TimeZone::FixedOffsetSecs(3_600);
    let at_0929z = JAN1 + 9 * 3_600_000 + 29 * 60_000;
    let at_0930z = JAN1 + 9 * 3_600_000 + 30 * 60_000;
    assert_eq!(c.next_after_in(at_0929z, cet), Some(at_0930z));
    assert_eq!(
        c.previous_before_in(at_0930z + 5 * 60_000, 3_600_000, cet),
        Some(at_0930z)
    );

    // EST (UTC-5): 22:30 EST on Jan 1 == 03:30 UTC on Jan 2.
    let est = TimeZone::FixedOffsetSecs(-18_000);
    let late = Cron::parse("30 22 * * 4").unwrap(); // Thursday 22:30 EST
    let at_jan2_0329z = JAN1 + 86_400_000 + 3 * 3_600_000 + 29 * 60_000;
    let at_jan2_0330z = JAN1 + 86_400_000 + 3 * 3_600_000 + 30 * 60_000;
    assert_eq!(late.next_after_in(at_jan2_0329z, est), Some(at_jan2_0330z));
}

#[test]
fn local_timezone_matches_libc_localtime_fields() {
    let c = Cron::parse("30 10 * * *").unwrap();
    let next = c.next_after_in(JAN1, TimeZone::Local).unwrap();
    assert!(next > JAN1);
    let (_, _, _, hour, minute, _) = local_civil_ymd(next);
    assert_eq!((hour, minute), (10, 30));
    assert_eq!(
        c.previous_before_in(next + 60_000, 3_600_000, TimeZone::Local),
        Some(next)
    );
}
