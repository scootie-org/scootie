use scootie_bus::state_keys_capnp::StateKey;
use super::*;

#[test]
fn missing_vehicle_state_does_not_erase_tamper_baseline() {
    let dir = std::env::temp_dir().join(format!("alarm-baseline-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let broker = std::sync::Arc::new(scootie_bus::broker::Broker::new(
        scootie_bus::settings::Schema::load(),
        dir.join("settings.toml"),
    ));
    broker.seed_settings().unwrap();
    let listener = scootie_bus::broker::bind(&socket).unwrap();
    std::thread::spawn(move || {
        let _ = scootie_bus::broker::serve(broker, listener);
    });
    let mut bus = Client::connect(&socket).unwrap();
    // Settings writes fsync settings.toml; tolerate slow host I/O under
    // parallel `cargo test`.
    bus.set_io_timeout(std::time::Duration::from_secs(5));
    bus.state_push(
        StateKey::Settings,
        &[(S_TRIGGER_HANDLEBAR.into(), Val::Text("true".into()))],
    )
    .unwrap();
    let mut service = Service::new(ServiceConfig::default());
    service.seen_handlebar_lock = Some("locked".into());
    service.handlebar_trigger_enabled = true;
    bus.set_work_deadline(Some(std::time::Instant::now()));
    service.read_watched(&mut bus);
    assert_eq!(service.seen_handlebar_lock.as_deref(), Some("locked"));
    bus.set_work_deadline(None);
    service.read_watched(&mut bus); // Broker is reachable but owner has not republished yet.
    assert_eq!(service.seen_handlebar_lock.as_deref(), Some("locked"));
    bus.state_push(
        StateKey::Vehicle,
        &[(F_HANDLEBAR_LOCK.into(), Val::Text("unlocked".into()))],
    )
    .unwrap();
    service.read_watched(&mut bus);
    assert!(service
        .journal
        .iter()
        .any(|line| line.contains("locked→unlocked")));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn only_a_complete_success_reply_confirms_wake_preparation() {
    assert!(wake_profile_confirmed(
        br#"{"programmed": true, "profile": "armed-hibernation"}"#
    ));
    for reply in [
        br#"{"programmed":true,"profile":"idle"}"#.as_slice(),
        br#"{"programmed":false,"profile":"armed-hibernation"}"#,
        br#"{"programmed":true}"#,
        br#"{"programmed":true,"profile":"armed-hibernation""#,
    ] {
        assert!(!wake_profile_confirmed(reply));
    }
    for state in [
        "suspending",
        "suspending-imminent",
        "hibernating-for",
        "hibernating-for-imminent",
    ] {
        assert!(is_hibernating_imminent(state));
    }
}

#[test]
fn unverified_profile_retry_never_expires_the_inhibitor() {
    assert_eq!(PREPARE_HIBERNATION_RETRY_MS, 5_000);
    assert!(!INHIBIT_ALARM_PROFILE.ends_with(":suspend-only"));
    assert!(hold_expired(Some(5_000), 5_000));
    assert!(!hold_expired(None, u64::MAX));
}

#[test]
fn start_clears_crash_orphaned_alarm_inhibitors() {
    let dir = std::env::temp_dir().join(format!(
        "alarm-stale-inhibits-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let broker = std::sync::Arc::new(scootie_bus::broker::Broker::new(
        scootie_bus::settings::Schema::load(),
        dir.join("settings.toml"),
    ));
    broker.seed_settings().unwrap();
    let listener = scootie_bus::broker::bind(&socket).unwrap();
    std::thread::spawn(move || {
        let _ = scootie_bus::broker::serve(broker, listener);
    });
    let mut bus = Client::connect(&socket).unwrap();
    bus.set_io_timeout(std::time::Duration::from_secs(5));
    bus.state_push(
        StateKey::Settings,
        &[(S_ENABLED.into(), Val::Text("false".into()))],
    )
    .unwrap();
    for member in [
        INHIBIT_ALARM,
        "scootie-alarm:delay",
        "scootie-alarm:suspend-only",
        INHIBIT_ALARM_PROFILE,
        "scootie-alarm-motion:suspend-only",
        "other-service",
    ] {
        bus.set_add(SET_POWER_INHIBITS, member).unwrap();
    }

    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut bus, 0, 1_700_000_000_000).unwrap();

    let remaining = bus.set_all(SET_POWER_INHIBITS).unwrap();
    assert_eq!(remaining, vec!["other-service".to_string()]);
    let _ = std::fs::remove_dir_all(dir);
}
