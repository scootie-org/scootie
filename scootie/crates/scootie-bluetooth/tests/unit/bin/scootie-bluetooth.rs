use super::*;

#[test]
fn an_idle_loop_sleeps_at_least_500_ms() {
    // Link up with no negotiation/keepalive/check-in deadline armed.
    assert_eq!(sleep_budget(None, 1_000), 500);
    assert_eq!(sleep_budget(Some(60_000), 1_000), 500);
    // Keepalive/negotiation deadlines still fire on time.
    assert_eq!(sleep_budget(Some(1_200), 1_000), 200);
    assert_eq!(sleep_budget(Some(900), 1_000), 1);
}
