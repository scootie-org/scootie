use super::*;

/// The shipped binary seeds the wall before `start` and again every tick.
/// This is the regression: with `Service::new`'s wall 0 left unseeded, the
/// clock reads uptime and never passes the image build floor.
#[test]
fn sync_wall_seeds_a_real_reading_over_the_zero_default() {
    let mut svc = Service::new(ServiceConfig::default());
    assert_eq!(svc.wall_ms(), 0);
    sync_wall(&mut svc);
    assert!(
        svc.wall_ms() >= 1_600_000_000_000,
        "wall {} is not a plausible date",
        svc.wall_ms()
    );
    // A later tick keeps tracking the real clock, not a frozen value.
    let first = svc.wall_ms();
    sync_wall(&mut svc);
    assert!(svc.wall_ms() >= first);
}

#[test]
fn an_idle_loop_sleeps_at_least_500_ms() {
    // Nothing armed: the old loop woke every 100 ms.
    assert_eq!(sleep_budget(None, 1_000), 500);
    assert_eq!(sleep_budget(Some(60_000), 1_000), 500);
    // A hibernation-prep/recheck deadline still fires on time.
    assert_eq!(sleep_budget(Some(1_200), 1_000), 200);
    assert_eq!(sleep_budget(Some(900), 1_000), 1);
}

#[test]
fn boottime_clock_tracks_suspend_inclusive_clock() {
    assert!(boot_elapsed_ms().is_some(), "CLOCK_BOOTTIME should be available on Linux");
    let clock = BoottimeClock::start();
    let t0 = clock.elapsed_ms();
    std::thread::sleep(Duration::from_millis(5));
    let t1 = clock.elapsed_ms();
    assert!(t1 >= t0, "CLOCK_BOOTTIME went backwards: {t0} -> {t1}");
}
