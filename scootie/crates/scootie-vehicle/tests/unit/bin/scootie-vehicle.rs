use super::*;

#[test]
fn wait_budget_keeps_debounce_deadlines_and_sleeps_up_to_60s_when_idle() {
    // Nothing armed: state, sets, and queues are push-driven, so idle sleeps up to 60 s.
    assert_eq!(sleep_budget(None, 1_000_000), 60_000);
    // A far timer does not exceed the 60 s idle cap.
    assert_eq!(sleep_budget(Some(1_000_000 + 120_000), 1_000_000), 60_000);
    // Blinker/PWM and debounce deadlines still fire on time.
    assert_eq!(sleep_budget(Some(1_000_800), 1_000_000), 800);
    assert_eq!(sleep_budget(Some(1_000_400), 1_000_000), 400);
    assert_eq!(sleep_budget(Some(1_000_020), 1_000_000), 20);
    // A due timer does not spin at 0 ms.
    assert_eq!(sleep_budget(Some(999_000), 1_000_000), 1);
}
