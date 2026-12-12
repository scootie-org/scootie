use super::*;

#[test]
fn an_idle_loop_sleeps_at_least_500_ms() {
    // No telemetry/interrupt/settle deadline: sleep up to the 500 ms idle cap.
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

#[test]
fn live_bus_mirrors_alarm_and_power_manager_without_polling() {
    use scootie_bus::broker::{bind, serve, Broker, Val};
    use scootie_bus::settings::Schema;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-motion-live-bus-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let broker = Broker::new(Schema::load(), dir.join("settings.toml"));
    broker.seed_settings().unwrap();
    let listener = bind(&socket).unwrap();
    let broker = Arc::new(broker);
    std::thread::spawn(move || {
        let _ = serve(broker, listener);
    });

    let mut peer = Client::connect(&socket).expect("peer connect");
    peer.state_push(
        StateKey::Alarm,
        &[("status".into(), Val::Text("disarmed".into()))],
    )
    .unwrap();
    peer.state_push(
        StateKey::PowerManager,
        &[("state".into(), Val::Text("running".into()))],
    )
    .unwrap();

    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    let mut live = live_bus_builder()
        .wake(Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        }))
        .connect(&socket)
        .expect("live connect");
    assert!(live.mirror().is_connected());

    assert_eq!(
        live.state_get(StateKey::Alarm)
            .unwrap()
            .get("status")
            .map(ToString::to_string)
            .as_deref(),
        Some("disarmed")
    );
    assert_eq!(
        live.state_get(StateKey::PowerManager)
            .unwrap()
            .get("state")
            .map(ToString::to_string)
            .as_deref(),
        Some("running")
    );

    let gen0 = live.generation();
    peer.state_push(
        StateKey::Alarm,
        &[("status".into(), Val::Text("armed".into()))],
    )
    .unwrap();
    let gen1 = live.wait_change(gen0, Duration::from_secs(2));
    assert_ne!(gen1, gen0, "mirror must receive pushed alarm delta");
    assert!(wakes.load(Ordering::SeqCst) > 0);
    assert_eq!(
        live.state_get(StateKey::Alarm)
            .unwrap()
            .get("status")
            .map(ToString::to_string)
            .as_deref(),
        Some("armed")
    );

    live.stop();
    assert!(live.state_get(StateKey::Alarm).is_err());
    assert!(live.state_get(StateKey::PowerManager).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}
