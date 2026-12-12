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
    // Nothing armed: sleep up to the 500 ms idle cap.
    assert_eq!(sleep_budget(None, 1_000), 500);
    assert_eq!(sleep_budget(Some(60_000), 1_000), 500);
    // A hibernation-prep/recheck deadline still fires on time.
    assert_eq!(sleep_budget(Some(1_200), 1_000), 200);
    assert_eq!(sleep_budget(Some(900), 1_000), 1);
}

#[test]
fn boottime_clock_tracks_suspend_inclusive_clock() {
    assert!(
        boot_elapsed_ms().is_some(),
        "CLOCK_BOOTTIME should be available on Linux"
    );
    let clock = BoottimeClock::start();
    let t0 = clock.elapsed_ms();
    std::thread::sleep(Duration::from_millis(5));
    let t1 = clock.elapsed_ms();
    assert!(t1 >= t0, "CLOCK_BOOTTIME went backwards: {t0} -> {t1}");
}

#[test]
fn live_bus_mirrors_watched_state_and_inhibitors_and_fails_closed_when_stopped() {
    use crate::bus::{live_bus_builder, SET_POWER_INHIBITS};
    use scootie_bus::broker::{bind, serve, Broker, Val};
    use scootie_bus::client::Client;
    use scootie_bus::settings::Schema;
    use scootie_bus::state_keys_capnp::StateKey;
    use std::sync::Arc;

    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("bus.sock");
    let broker = Broker::new(Schema::load(), dir.path().join("settings.toml"));
    broker.seed_settings().unwrap();
    let listener = bind(&socket).unwrap();
    let broker = Arc::new(broker);
    std::thread::spawn(move || {
        let _ = serve(broker, listener);
    });

    let mut peer = Client::connect(&socket).expect("peer connect");
    peer.state_push(
        StateKey::Vehicle,
        &[("state".into(), Val::Text("parked".into()))],
    )
    .unwrap();
    peer.state_push(
        StateKey::Gps,
        &[("synced-at".into(), Val::Text("1700000000".into()))],
    )
    .unwrap();
    peer.state_push(
        StateKey::Clock,
        &[("source".into(), Val::Text("ntp".into()))],
    )
    .unwrap();
    peer.set_add(SET_POWER_INHIBITS, "scootie-modem").unwrap();

    let mut live = live_bus_builder().connect(&socket).expect("live connect");
    assert!(
        live.mirror().is_connected(),
        "mirror should seed on connect"
    );
    assert_eq!(
        live.state_get(StateKey::Vehicle)
            .unwrap()
            .get("state")
            .map(ToString::to_string)
            .as_deref(),
        Some("parked")
    );
    assert_eq!(
        live.state_get(StateKey::Gps)
            .unwrap()
            .get("synced-at")
            .map(ToString::to_string)
            .as_deref(),
        Some("1700000000")
    );
    assert_eq!(
        live.state_get(StateKey::Clock)
            .unwrap()
            .get("source")
            .map(ToString::to_string)
            .as_deref(),
        Some("ntp")
    );
    assert_eq!(
        live.set_all(SET_POWER_INHIBITS).unwrap(),
        vec!["scootie-modem".to_string()]
    );

    // Push update from peer wakes `wait_change` and updates in-memory mirror.
    let gen0 = live.generation();
    peer.state_push(
        StateKey::Vehicle,
        &[("state".into(), Val::Text("stand-by".into()))],
    )
    .unwrap();
    let gen1 = live.wait_change(gen0, Duration::from_secs(2));
    assert_ne!(gen1, gen0, "wait_change should wake on state delta");
    assert_eq!(
        live.state_get(StateKey::Vehicle)
            .unwrap()
            .get("state")
            .map(ToString::to_string)
            .as_deref(),
        Some("stand-by")
    );

    // QueueSend on Q_POWER / Q_GOVERNOR wakes `wait_change` and marks dirty queues.
    let gen1 = live.generation();
    peer.queue_send(crate::bus::Q_POWER, b"run").unwrap();
    let gen2 = live.wait_change(gen1, Duration::from_secs(2));
    assert_ne!(gen2, gen1, "wait_change should wake on Q_POWER QueueReady");
    let dirty_q = live.take_dirty_queues();
    assert!(
        dirty_q.contains(crate::bus::Q_POWER),
        "Q_POWER must be in dirty queues: {dirty_q:?}"
    );
    assert_eq!(
        live.queue_try_receive(crate::bus::Q_POWER).unwrap(),
        Some(b"run".to_vec())
    );

    // Stopping the mirror must fail closed on watched reads & inhibitors.
    live.stop();
    assert!(
        live.set_all(SET_POWER_INHIBITS).is_err(),
        "disconnected mirror must not report empty inhibitor set"
    );
    assert!(live.state_get(StateKey::Vehicle).is_err());
}
