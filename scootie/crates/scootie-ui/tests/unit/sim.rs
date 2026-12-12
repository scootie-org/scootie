use super::*;
use scootie_bus::state_keys_capnp::StateKey;

fn pushed(sim: &Sim, key: StateKey) -> Vec<(String, Val)> {
    let mut out = Vec::new();
    for op in sim.ops() {
        if let Op::Push(k, f) = op {
            if *k == key {
                out.extend(f.clone());
            }
        }
    }
    out
}

/// The effective value of a field: the **last** push wins (the broker
/// overwrites, so a preset's later push is what the dashboard sees).
fn field<'a>(fields: &'a [(String, Val)], name: &str) -> Option<&'a Val> {
    fields.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v)
}

#[test]
fn parked_preset_writes_the_reference_state() {
    let s = Sim::new().preset("parked");
    let v = pushed(&s, StateKey::Vehicle);
    assert_eq!(field(&v, "state"), Some(&t("parked")));
    assert_eq!(field(&v, "kickstand"), Some(&t("down")));

    let b0 = pushed(&s, StateKey::Battery0);
    assert_eq!(field(&b0, "charge"), Some(&i(80)));
    assert_eq!(field(&b0, "voltage"), Some(&i(42_000 + 80 * 168)));
    assert_eq!(field(&b0, "low-soc"), Some(&t("false")));

    let e = pushed(&s, StateKey::EngineEcu);
    assert_eq!(field(&e, "speed"), Some(&i(0)));

    let n = pushed(&s, StateKey::Navigation);
    assert_eq!(field(&n, "road-name"), Some(&t("Alexanderplatz")));
    assert_eq!(field(&n, "speed-limit"), Some(&t("30")));

    let sc = pushed(&s, StateKey::Scooter);
    assert_eq!(field(&sc, "temperature"), Some(&t("18.5")));

    let cb = pushed(&s, StateKey::CbBattery);
    assert_eq!(field(&cb, "charge"), Some(&i(95)));
    assert_eq!(field(&cb, "present"), Some(&t("true")));
}

#[test]
fn battery_derives_voltage_and_low_soc() {
    let s = Sim::new().battery(1, 8);
    let b1 = pushed(&s, StateKey::Battery1);
    assert_eq!(field(&b1, "charge"), Some(&i(8)));
    assert_eq!(field(&b1, "voltage"), Some(&i(42_000 + 8 * 168)));
    assert_eq!(
        field(&b1, "remaining-capacity"),
        Some(&i((8 * 47_000 + 50) / 100))
    );
    assert_eq!(field(&b1, "low-soc"), Some(&t("true")));
}

#[test]
fn theme_is_a_settings_write() {
    let s = Sim::new().theme("light");
    let st = pushed(&s, StateKey::Settings);
    assert_eq!(field(&st, "dashboard.theme"), Some(&t("light")));
}

#[test]
fn faults_use_expected_set_names() {
    let s = Sim::new()
        .fault("engine-ecu", 35)
        .fault_clear("battery:0", 12);
    assert!(s
        .ops()
        .contains(&Op::SetAdd("engine-ecu:fault".into(), "35".into())));
    assert!(s
        .ops()
        .contains(&Op::SetRemove("battery:0:fault".into(), "12".into())));
    assert_eq!(fault_set("vehicle"), "vehicle:fault");
}

#[test]
fn faults_clear_covers_every_simulated_source() {
    let s = Sim::new().faults_clear();
    for source in FAULT_SOURCES {
        assert!(
            s.ops()
                .iter()
                .any(|op| matches!(op, Op::SetClear(set) if set == &fault_set(source))),
            "no clear for {source}"
        );
    }
}

#[test]
fn shutdown_is_the_one_bus_driven_screen_jump() {
    let s = Sim::new().vehicle_state(STATE_SHUTTING_DOWN);
    let v = pushed(&s, StateKey::Vehicle);
    assert_eq!(field(&v, "state"), Some(&t("shutting-down")));
}

#[test]
fn presets_compose_from_parked() {
    let ready = Sim::new().preset("ready");
    assert_eq!(
        field(&pushed(&ready, StateKey::Vehicle), "state"),
        Some(&t("ready-to-drive"))
    );
    assert_eq!(
        field(&pushed(&ready, StateKey::Vehicle), "kickstand"),
        Some(&t("up"))
    );
    // ready still carries parked's battery state.
    assert_eq!(
        field(&pushed(&ready, StateKey::Battery0), "charge"),
        Some(&i(80))
    );

    let low = Sim::new().preset("low-battery");
    assert_eq!(
        field(&pushed(&low, StateKey::Battery0), "charge"),
        Some(&i(8))
    );
    assert_eq!(
        field(&pushed(&low, StateKey::Battery1), "charge"),
        Some(&i(5))
    );

    let single = Sim::new().preset("single-battery");
    assert_eq!(
        field(&pushed(&single, StateKey::Battery1), "present"),
        Some(&t("false"))
    );
}

#[test]
fn autodrive_ramps_speed_and_accumulates_distance() {
    let mut d = AutoDrive::start(25.0, 0, [80.0, 75.0]);
    // One second = 5 km/h at the configured ramp rate.
    let ops = d.tick(1000);
    assert_eq!(d.speed_kmh, 5.0);
    let e: Vec<_> = ops
        .iter()
        .filter_map(|op| match op {
            Op::Push(StateKey::EngineEcu, f) => Some(f),
            _ => None,
        })
        .flatten()
        .cloned()
        .collect();
    assert_eq!(field(&e, "speed"), Some(&i(5)));

    // Keep ticking to the cap and check the distance grows.
    for _ in 0..10 {
        d.tick(1000);
    }
    assert_eq!(d.speed_kmh, 25.0, "clamped at the target");
    // ~ (5+10+15+20+25*7)/3.6 m over 11 s.
    assert!(d.distance_m > 50.0);

    // `engine-ecu.odometer` is metres, and it tracks the distance travelled
    // (per-tick rounding drifts by at most a metre or two).
    let e: Vec<_> = d
        .tick(1000)
        .into_iter()
        .filter_map(|op| match op {
            Op::Push(StateKey::EngineEcu, f) => Some(f),
            _ => None,
        })
        .flatten()
        .collect();
    let odometer_m = match field(&e, "odometer") {
        Some(Val::Int(m)) => *m,
        other => panic!("odometer not an int: {other:?}"),
    };
    assert!(
        (odometer_m as f64 - d.distance_m).abs() <= 2.0,
        "odometer {odometer_m} m vs distance {:.1} m",
        d.distance_m
    );
    assert!(odometer_m > 50, "odometer must be metres, not 100 m units");
}

#[test]
fn autodrive_retarget_keeps_speed_and_fractional_distance() {
    let mut drive = AutoDrive::start(25.0, 1000, [80.0, 75.0]);
    for _ in 0..240 {
        drive.tick(250);
    }
    assert_eq!(drive.odometer_m, 1000 + drive.distance_m.round() as i64);
    let distance = drive.distance_m;
    drive.set_target(45.0);
    assert_eq!(drive.speed_kmh, 25.0);
    drive.tick(250);
    assert!(drive.speed_kmh > 25.0 && drive.speed_kmh < 45.0);
    assert!(drive.distance_m > distance);
}

#[test]
fn autodrive_stop_returns_to_zero() {
    let mut d = AutoDrive::start(25.0, 0, [80.0, 75.0]);
    for _ in 0..5 {
        d.tick(1000);
    }
    assert_eq!(d.speed_kmh, 25.0);
    d.target_kmh = 0.0;
    // 5 km/h per second → 5 s to stop.
    for _ in 0..5 {
        d.tick(1000);
    }
    assert_eq!(d.speed_kmh, 0.0);
}

#[test]
fn route_pause_resume_and_reset_preserve_trip_but_control_the_cursor() {
    let mut drive = AutoDrive::start(36.0, 1000, [80.0, 75.0]);
    drive.set_route(Some(SimRoute::berlin()));
    assert!(drive.paused());
    assert!(drive.tick(1000).is_empty());
    drive.resume();
    for _ in 0..40 {
        drive.tick(250);
    }
    let cursor = drive.route_distance_m;
    let odometer = drive.odometer_m;
    assert!(cursor > 50.0);
    drive.pause();
    assert!(drive.tick(60_000).is_empty());
    assert_eq!(drive.route_distance_m, cursor);
    assert_eq!(drive.odometer_m, odometer);
    drive.resume();
    drive.tick(1000);
    assert!(drive.route_distance_m > cursor);
    drive.reset_route();
    assert_eq!(drive.route_distance_m, 0.0);
    assert!(drive.paused());
    assert!(
        drive.odometer_m >= odometer,
        "rewinding must not rewind the odometer"
    );
}

#[test]
fn route_arrival_stops_at_endpoint_without_adding_distance_past_it() {
    let route =
        SimRoute::from_geojson(r#"{"type":"LineString","coordinates":[[0,0],[0.001,0]]}"#).unwrap();
    let length = route.length_m();
    let mut drive = AutoDrive::start(100.0, 1000, [80.0, 75.0]);
    drive.set_route(Some(route));
    drive.resume();
    let ops = drive.tick(60_000);
    assert!(drive.finished() && drive.paused());
    assert_eq!(drive.speed_kmh, 0.0);
    assert_eq!(drive.odometer_m, 1000 + length.round() as i64);
    let state = Sim {
        ops,
        ..Default::default()
    };
    assert_eq!(
        field(&pushed(&state, StateKey::Gps), "longitude"),
        Some(&t("0.001000"))
    );
    assert_eq!(
        field(&pushed(&state, StateKey::Gps), "speed"),
        Some(&t("0.00"))
    );
    assert_eq!(
        field(&pushed(&state, StateKey::Navigation), "route-arrived"),
        Some(&Val::Bool(true))
    );
    drive.resume();
    assert!(
        drive.tick(60_000).is_empty(),
        "resume cannot drive past the destination"
    );
    drive.reset_route();
    assert!(!drive.finished());
}

#[test]
fn controls_cover_the_expected_command_list() {
    let names: Vec<&str> = CONTROLS.iter().map(|(c, _)| *c).collect();
    for needle in [
        "speed",
        "autodrive",
        "battery",
        "cbb",
        "state",
        "fault",
        "theme",
        "map",
        "screen shutdown",
        "preset",
    ] {
        assert!(
            names.iter().any(|n| n.starts_with(needle)),
            "controls missing {needle}"
        );
    }
}

#[test]
fn no_consumer_entries_name_a_field_and_a_reason() {
    for (field, why) in NO_CONSUMER {
        assert!(!field.is_empty() && !why.is_empty());
    }
}
