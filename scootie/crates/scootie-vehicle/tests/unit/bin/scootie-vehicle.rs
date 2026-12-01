use super::*;

#[test]
fn wait_budget_keeps_debounce_deadlines_and_caps_bus_poll_latency() {
    // Nothing armed: cap command latency without polling physical edges.
    assert_eq!(sleep_budget(None, 1_000_000), 100);
    // A far timer does not pull the idle loop below the cap.
    assert_eq!(sleep_budget(Some(1_000_000 + 120_000), 1_000_000), 100);
    // Blinker/PWM and debounce deadlines still fire on time.
    assert_eq!(sleep_budget(Some(1_000_800), 1_000_000), 100);
    assert_eq!(sleep_budget(Some(1_000_400), 1_000_000), 100);
    assert_eq!(sleep_budget(Some(1_000_020), 1_000_000), 20);
    // A due timer does not spin at 0 ms.
    assert_eq!(sleep_budget(Some(999_000), 1_000_000), 1);
}
