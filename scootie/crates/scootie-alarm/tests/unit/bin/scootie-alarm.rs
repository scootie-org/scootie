use super::*;

#[test]
fn an_idle_loop_sleeps_at_least_500_ms() {
    // Nothing armed: sleep up to the 500 ms idle cap.
    assert_eq!(sleep_budget(None, 1_000), 500);
    assert_eq!(sleep_budget(Some(60_000), 1_000), 500);
    // Horn/blink/suspend-hold timers still fire on time.
    assert_eq!(sleep_budget(Some(1_250), 1_000), 250);
    assert_eq!(sleep_budget(Some(900), 1_000), 1);
}

fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn socket_parsing_consumes_the_same_argv() {
    assert_eq!(
        parse_socket(&argv(&["scootie-alarm"])),
        scootie_bus::DEFAULT_SOCKET
    );
    assert_eq!(
        parse_socket(&argv(&["scootie-alarm", "--socket", "/tmp/a.sock"])),
        "/tmp/a.sock"
    );
    // The pair is consumed; a later bare argument still overrides it.
    assert_eq!(
        parse_socket(&argv(&[
            "scootie-alarm",
            "--socket",
            "/tmp/a.sock",
            "/tmp/b.sock",
        ])),
        "/tmp/b.sock"
    );
    // A trailing `--socket` has no value: ignored, like the bare-arg arm.
    assert_eq!(
        parse_socket(&argv(&["scootie-alarm", "--socket"])),
        scootie_bus::DEFAULT_SOCKET
    );
    // Its value is taken verbatim, even when it looks like a flag.
    assert_eq!(
        parse_socket(&argv(&["scootie-alarm", "--socket", "--help"])),
        "--help"
    );
}

#[test]
fn live_bus_mirrors_watched_state_and_drives_service_without_polling() {
    use crate::bus::{live_bus_builder, SET_POWER_INHIBITS};
    use scootie_bus::broker::{bind, serve, Broker, Val};
    use scootie_bus::client::Client;
    use scootie_bus::settings::Schema;
    use scootie_bus::state_keys_capnp::StateKey;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-alarm-live-bus-{}-{nanos}",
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
        StateKey::Settings,
        &[("alarm.enabled".into(), Val::Text("true".into()))],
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

    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut live, 0, 1_700_000_000_000).unwrap();

    let gen0 = live.generation();
    peer.state_push(
        StateKey::Vehicle,
        &[("state".into(), Val::Text("stand-by".into()))],
    )
    .unwrap();
    let gen1 = live.wait_change(gen0, Duration::from_secs(2));
    assert_ne!(gen1, gen0, "mirror must receive pushed vehicle delta");
    assert!(wakes.load(Ordering::SeqCst) > 0);

    svc.pump(&mut live);
    let status = peer
        .state_get(StateKey::Alarm)
        .unwrap()
        .get("status")
        .map(ToString::to_string);
    assert_eq!(status.as_deref(), Some("delay-armed"));

    // Mirror tracks `SET_POWER_INHIBITS` too.
    let gen2 = live.generation();
    let _ = live.wait_change(gen2, Duration::from_millis(200));
    let members = live.set_all(SET_POWER_INHIBITS).unwrap();
    assert!(
        members.iter().any(|m| m == crate::bus::INHIBIT_ALARM),
        "expected alarm inhibitor in mirrored set, got {members:?}"
    );

    live.stop();
    assert!(live.state_get(StateKey::Vehicle).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}
