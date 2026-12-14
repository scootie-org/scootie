use super::*;

#[test]
fn timer_clamps_and_disables() {
    let mut t = Timer::new(120 * 3_600_000);
    t.set_value(30, 0);
    assert_eq!(t.duration_ms(), MIN_TIMER_SECONDS * 1000);
    t.set_value(0, 0);
    assert!(!t.active() || !t.enabled);
}

#[test]
fn timer_fires_once_while_active() {
    let mut t = Timer::new(600_000);
    t.reset(true, 0);
    assert!(!t.poll(599_999));
    assert!(t.poll(600_000));
    assert!(!t.poll(700_000));
}

#[test]
fn scheduler_defers_then_dispatches_on_standby() {
    let mut s = Scheduler::new_in(604_800, TimeZone::Utc);
    s.start(0, 0);
    s.set_clock_valid(true);
    s.set_cron("0 22 * * *", 0);
    s.set_duration_ms(8 * 3_600_000);
    s.set_enabled(true, 0);
    s.set_time_synced(true, 0, 0);
    // 2026-01-01T22:00Z
    let fire_at = 1_767_225_600_000 + 22 * 3_600_000;
    // Vehicle is mobile: the fire defers.
    assert_eq!(s.tick(fire_at, 1000), None);
    assert!(s.pending_wake().is_some());
    // Entering stand-by late dispatches with the preserved target.
    let secs = s.on_vehicle_state("stand-by", fire_at + 3_600_000);
    assert!(secs.is_some());
}

#[test]
fn gate_suppresses_until_time_synced() {
    let mut s = Scheduler::new_in(604_800, TimeZone::Utc);
    s.start(0, 0);
    s.set_clock_valid(true);
    s.set_cron("0 22 * * *", 0);
    s.set_duration_ms(3_600_000);
    s.set_enabled(true, 0);
    s.on_vehicle_state("stand-by", 0);
    let fire_at = 1_767_225_600_000 + 22 * 3_600_000;
    // The gate is shut: the occurrence at `fire_at` is suppressed.
    assert_eq!(s.tick(fire_at, 0), None);
    // The latch opens on the first time signal; the next occurrence fires.
    assert_eq!(s.set_time_synced(true, fire_at - 60_000, 1000), None);
    assert!(s.tick(fire_at, 2000).is_some());
}

#[test]
fn rejects_frequent_schedule() {
    let mut s = Scheduler::new_in(604_800, TimeZone::Utc);
    s.start(0, 0);
    s.set_cron("*/5 * * * *", 0);
    // Rejected: cron stays unset.
    assert_eq!(s.tick(600_000, 0), None);
}

#[test]
fn fire_is_suppressed_when_clock_guard_is_invalid() {
    let mut s = Scheduler::new_in(604_800, TimeZone::Utc);
    s.start(0, 0);
    s.set_cron("0 22 * * *", 0);
    s.set_duration_ms(8 * 3_600_000);
    s.set_enabled(true, 0);
    s.set_clock_valid(true);
    s.set_time_synced(true, 0, 0);
    let fire_at = 1_767_225_600_000 + 22 * 3_600_000;
    // Parked/mobile: the fire is deferred to the wake-by target.
    assert_eq!(s.tick(fire_at, 1000), None);
    assert!(s.pending_wake().is_some());

    // The guard invalidates the clock: no dispatch while invalid, and the
    // pending target is retained rather than dropped.
    s.set_clock_valid(false);
    assert_eq!(s.tick(fire_at + 60_000, 2000), None);
    assert_eq!(s.on_vehicle_state("stand-by", fire_at + 60_000), None);
    assert!(s.pending_wake().is_some());

    // A plausible clock dispatches the retained target on the next entry.
    s.set_clock_valid(true);
    assert_eq!(s.on_vehicle_state("parked", fire_at + 60_000), None);
    assert!(s.on_vehicle_state("stand-by", fire_at + 60_000).is_some());
}

#[test]
fn scheduler_starts_clock_invalid() {
    let mut s = Scheduler::new_in(604_800, TimeZone::Utc);
    let fire_at = 1_767_225_600_000 + 22 * 3_600_000;
    // Start 30 s before the occurrence so the tick is not classified as a
    // wall-clock jump (which would rebind the next occurrence).
    s.start(fire_at - 30_000, 0);
    s.set_cron("0 22 * * *", fire_at - 30_000);
    s.set_duration_ms(3_600_000);
    s.set_enabled(true, fire_at - 30_000);
    s.on_vehicle_state("stand-by", fire_at - 30_000);
    // A fresh scheduler has no clock anchor: the latch alone cannot fire.
    assert_eq!(s.set_time_synced(true, fire_at - 30_000, 0), None);
    assert_eq!(s.tick(fire_at, 30_000), None);

    // Only a valid guard lets the same state dispatch.
    s.set_clock_valid(true);
    assert!(s.tick(fire_at, 31_000).is_some());
}
