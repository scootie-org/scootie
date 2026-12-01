use super::*;

#[test]
fn an_idle_loop_sleeps_at_least_500_ms() {
    // No telemetry/interrupt/settle deadline: the old loop woke every 20 ms.
    assert_eq!(sleep_budget(None, 1_000), 500);
    assert_eq!(sleep_budget(Some(60_000), 1_000), 500);
    // The 10 Hz sensor publish is real work, not an idle tick.
    assert_eq!(sleep_budget(Some(1_100), 1_000), 100);
    // An apply-settle boundary still fires on time.
    assert_eq!(sleep_budget(Some(1_040), 1_000), 40);
}

#[test]
fn sync_wall_seeds_unix_epoch_ms() {
    let mut svc = Service::new(ServiceConfig::default());
    assert_eq!(svc.wall_ms(), 0);
    sync_wall(&mut svc);
    assert!(
        svc.wall_ms() >= 1_600_000_000_000,
        "wall_ms {} is not a plausible Unix epoch ms",
        svc.wall_ms()
    );
}
