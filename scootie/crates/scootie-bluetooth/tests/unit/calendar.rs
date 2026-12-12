use super::add_years;

// UTC epoch timestamps for exact calendar-year arithmetic.
#[test]
fn years_are_calendar_years_not_365_day_steps() {
    // 2025-01-01 + 5 years spans leap day 2028: 2030-01-01.
    assert_eq!(add_years(1_735_689_600, 5), 1_893_456_000);
    // 2025-06-15T15:06:40Z + 5 years keeps the time of day.
    assert_eq!(add_years(1_750_000_000, 5), 1_907_766_400);
}

#[test]
fn missing_leap_day_normalizes_forward_to_march_first() {
    // 2024-02-29 + 5 years: 2029-03-01, not 2029-02-28.
    assert_eq!(add_years(1_709_164_800, 5), 1_867_017_600);
    // 2024-02-29 + 4 years lands on the 2028 leap day.
    assert_eq!(add_years(1_709_164_800, 4), 1_835_395_200);
    // The same normalization backwards: 2024-02-29 - 5 years is 2019-03-01.
    assert_eq!(add_years(1_709_164_800, -5), 1_551_398_400);
}

#[test]
fn negative_years_subtract_calendar_years() {
    assert_eq!(add_years(1_735_689_600, -5), 1_577_836_800); // 2020-01-01
}
