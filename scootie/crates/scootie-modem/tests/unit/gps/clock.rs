use super::*;

#[derive(Default)]
struct FakeClock {
    calls: Vec<i64>,
    fail: Option<String>,
}

impl ClockSetter for FakeClock {
    fn set_system_time(&mut self, unix_ms: i64) -> Result<(), GpsError> {
        self.calls.push(unix_ms);
        match &self.fail {
            Some(e) => Err(GpsError::Clock(e.clone())),
            None => Ok(()),
        }
    }
}

#[test]
fn epoch_constant_matches_civil_conversion() {
    assert_eq!(
        days_from_civil(2019, 4, 7) * 86_400 * 1000,
        MIN_VALID_GPS_MS
    );
    assert_eq!(WEEK_ROLLOVER_MS, 1024 * 7 * 86_400 * 1000);
}

#[test]
fn rfc3339_roundtrips_known_instants() {
    assert_eq!(parse_rfc3339("1970-01-01T00:00:00.000Z"), Some(0));
    assert_eq!(
        parse_rfc3339("2019-04-07T00:00:00Z"),
        Some(MIN_VALID_GPS_MS)
    );
    let s = "2026-04-10T12:34:56.789Z";
    let ms = parse_rfc3339(s).expect("parsed");
    assert_eq!(rfc3339(ms), s);
    // Fractions are zero-padded to milliseconds.
    assert_eq!(parse_rfc3339("2026-04-10T12:34:56.7Z"), Some(ms - 89));
    assert_eq!(parse_rfc3339("2026-04-10T12:34:56.78Z"), Some(ms - 9));
    assert_eq!(parse_rfc3339("2026-04-10T12:34:56.7891Z"), Some(ms));
    assert_eq!(
        rfc3339(parse_rfc3339("2019-04-07T00:00:00Z").unwrap()),
        "2019-04-07T00:00:00.000Z"
    );
}

#[test]
fn rfc3339_seconds_drops_the_fraction_like_go() {
    assert_eq!(rfc3339_seconds(0), "1970-01-01T00:00:00Z");
    assert_eq!(
        rfc3339_seconds(parse_rfc3339("2026-04-10T12:34:56.789Z").unwrap()),
        "2026-04-10T12:34:56Z"
    );
}

#[test]
fn rfc3339_rejects_bad_input() {
    for bad in [
        "",
        "2026-04-10",
        "2026-04-10T12:34:56",
        "2026-04-10T12:34:56+02:00",
        "2026-13-10T12:34:56Z",
        "2026-04-40T12:34:56Z",
        "2026-04-10T24:00:00Z",
        "2026-04-10T12:34:56.Z",
        "2026-04-10T12:34:56.abcZ",
        "garbage",
    ] {
        assert_eq!(parse_rfc3339(bad), None, "{bad:?}");
    }
}

#[test]
fn stale_receiver_is_advanced_one_rollover_period() {
    let old = parse_rfc3339("2006-04-10T00:00:00Z").unwrap();
    let (fixed, changed) = correct_week_rollover(old);
    assert!(changed);
    assert_eq!(fixed - old, WEEK_ROLLOVER_MS);
    assert!(fixed >= MIN_VALID_GPS_MS);
}

#[test]
fn current_epoch_timestamp_is_untouched() {
    let now = parse_rfc3339("2026-04-10T12:00:00Z").unwrap();
    assert_eq!(correct_week_rollover(now), (now, false));
    assert_eq!(
        correct_week_rollover(MIN_VALID_GPS_MS),
        (MIN_VALID_GPS_MS, false)
    );
}

#[test]
fn zero_timestamp_needs_several_rollovers_and_stays_in_epoch() {
    let (fixed, changed) = correct_week_rollover(0);
    assert!(changed);
    assert_eq!(fixed % WEEK_ROLLOVER_MS, 0);
    assert!(fixed >= MIN_VALID_GPS_MS);
    assert!(fixed < MIN_VALID_GPS_MS + WEEK_ROLLOVER_MS);
}

#[test]
fn pre_epoch_time_is_never_settable() {
    assert_eq!(settable_time(MIN_VALID_GPS_MS - 1), None);
    assert_eq!(settable_time(MIN_VALID_GPS_MS), Some(MIN_VALID_GPS_MS));
}

#[test]
fn set_clock_forwards_the_sample() {
    let mut clock = FakeClock::default();
    let now = parse_rfc3339("2026-04-10T12:00:00Z").unwrap();
    assert_eq!(set_clock(&mut clock, now), SetOutcome::Set);
    assert_eq!(clock.calls, vec![now]);
}

#[test]
fn set_clock_refuses_pre_epoch_without_calling_the_setter() {
    let mut clock = FakeClock::default();
    assert_eq!(
        set_clock(&mut clock, MIN_VALID_GPS_MS - 1),
        SetOutcome::Refused
    );
    assert_eq!(set_clock(&mut clock, 0), SetOutcome::Refused);
    assert!(
        clock.calls.is_empty(),
        "no system clock set from a pre-epoch value"
    );
}

#[test]
fn set_clock_reports_setter_failure() {
    let mut clock = FakeClock {
        fail: Some("chronyc not running".into()),
        ..FakeClock::default()
    };
    let now = parse_rfc3339("2026-04-10T12:00:00Z").unwrap();
    assert_eq!(
        set_clock(&mut clock, now),
        SetOutcome::Failed(GpsError::Clock("chronyc not running".into()))
    );
    assert_eq!(clock.calls, vec![now]);
}

#[test]
fn chrony_setter_reports_success_and_failure() {
    let mut ok = ChronySetter {
        program: "/bin/true",
    };
    assert_eq!(ok.set_system_time(MIN_VALID_GPS_MS), Ok(()));

    let mut rejected = ChronySetter {
        program: "/bin/false",
    };
    let err = rejected
        .set_system_time(MIN_VALID_GPS_MS)
        .unwrap_err()
        .to_string();
    assert!(err.contains("chronyc settime"), "{err}");

    let mut missing = ChronySetter {
        program: "/nonexistent/chronyc",
    };
    let err = missing
        .set_system_time(MIN_VALID_GPS_MS)
        .unwrap_err()
        .to_string();
    assert!(err.contains("spawn"), "{err}");
    assert_eq!(ChronySetter::default().program, "chronyc");
}

#[test]
fn chronyc_argument_is_utc_civil_time() {
    assert_eq!(chronyc_time(0), "01 Jan 1970 00:00:00");
    assert_eq!(chronyc_time(MIN_VALID_GPS_MS), "07 Apr 2019 00:00:00");
    assert_eq!(
        chronyc_time(parse_rfc3339("2026-04-10T12:34:56.789Z").unwrap()),
        "10 Apr 2026 12:34:56"
    );
}
