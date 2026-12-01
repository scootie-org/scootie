use super::*;

fn state(fields: &[(&str, &str, &str)]) -> Json {
    let mut root = Json::obj();
    for (wire, field, value) in fields {
        let inner = match root.get(wire) {
            Some(Json::Object(m)) => Json::Object(m.clone()),
            _ => Json::obj(),
        };
        root = root.set(wire, inner.set(field, Json::str(*value)));
    }
    root
}

/// Seed the baseline from `initial`, then run one detector pass on `next`.
fn events(initial: &Json, next: &Json) -> Vec<String> {
    let mut svc = Service::new(ServiceConfig::default());
    svc.baseline_events(initial);
    svc.detect_events(next);
    svc.event_buffer
}

fn only(initial: &Json, next: &Json) -> String {
    let frames = events(initial, next);
    assert_eq!(
        frames.len(),
        1,
        "expected exactly one event, got {frames:?}"
    );
    frames.into_iter().next().unwrap()
}

#[test]
fn failed_event_send_preserves_the_bounded_backlog_for_retry() {
    struct Link {
        fail: bool,
        sent: usize,
    }
    impl CloudLink for Link {
        fn connect(&mut self, _: &str) -> Result<(), crate::device::LinkError> {
            Ok(())
        }
        fn send(&mut self, _: &str) -> Result<(), crate::device::LinkError> {
            if self.fail {
                Err(crate::device::LinkError::Io("offline".into()))
            } else {
                self.sent += 1;
                Ok(())
            }
        }
        fn recv(&mut self) -> Result<Option<String>, crate::device::LinkError> {
            Ok(None)
        }
        fn close(&mut self) {}
    }
    let mut svc = Service::new(ServiceConfig::default());
    svc.conn = Conn::Connected;
    svc.topic_event("events:faults", b"+\t42\tengine");
    let mut link = Link {
        fail: true,
        sent: 0,
    };
    svc.flush_events(&mut link);
    assert_eq!(svc.event_buffer.len(), 1);
    assert_eq!(svc.stats.events_sent, 0);
    link.fail = false;
    svc.flush_events(&mut link);
    assert!(svc.event_buffer.is_empty());
    assert_eq!(link.sent, 1);
}

#[test]
fn tiny_or_zero_offline_limits_still_have_a_finite_hard_cap() {
    for requested in [0, 1, 2, 1001] {
        let mut svc = Service::new(ServiceConfig {
            buffer_max: requested,
            ..ServiceConfig::default()
        });
        for _ in 0..2100 {
            svc.buffer_snapshot(Json::obj());
        }
        assert!(svc.buffer.len() <= requested.clamp(1, 1000));
    }
}

#[test]
fn topic_backlog_is_bounded_and_invalid_events_do_not_enter_it() {
    let mut svc = Service::new(ServiceConfig {
        buffer_max: 2,
        ..ServiceConfig::default()
    });
    for code in 0..10 {
        svc.topic_event("events:faults", format!("+\t{code}\tengine").as_bytes());
    }
    assert_eq!(svc.event_buffer.len(), 2);
    assert!(svc.event_buffer[0].contains("\"code\":8"));
    svc.topic_event("events:faults", b"garbage");
    svc.topic_event("ota:errors", br#"{"event":"reset"}"#);
    assert_eq!(svc.event_buffer.len(), 2);
}

#[test]
fn baseline_suppresses_every_cold_start_event() {
    let initial = state(&[
        ("internet", "status", "connected"),
        ("gps", "state", "fix-established"),
        ("alarm", "alarm-active", "true"),
        ("battery:0", "charge", "90"),
        ("battery:0", "present", "true"),
        ("battery:0", "temperature", "30"),
        ("cb-battery", "charge", "90"),
        ("power-manager", "state", "active"),
        ("power-manager", "nrf-reset-reason", "0"),
        ("vehicle", "handlebar:lock-sensor", "locked"),
        ("vehicle", "seatbox:lock", "closed"),
        ("engine-ecu", "temperature", "40"),
        ("ota", "status", "idle"),
        ("alarm", "status", "armed"),
    ]);
    assert!(events(&initial, &initial).is_empty());
}

#[test]
fn battery_critical_is_emitted_when_present_and_at_or_below_ten() {
    let initial = state(&[
        ("battery:0", "present", "true"),
        ("battery:0", "charge", "11"),
    ]);
    let next = state(&[
        ("battery:0", "present", "true"),
        ("battery:0", "charge", "10"),
    ]);
    let frame = only(&initial, &next);
    assert!(frame.contains("\"event\":\"battery_critical\""), "{frame}");
    assert!(
        frame.contains("\"data\":{\"battery\":\"battery:0\",\"charge\":10}"),
        "{frame}"
    );
}

#[test]
fn battery_critical_is_suppressed_without_a_present_pack() {
    let initial = state(&[
        ("battery:1", "present", "false"),
        ("battery:1", "charge", "20"),
    ]);
    let next = state(&[
        ("battery:1", "present", "false"),
        ("battery:1", "charge", "5"),
    ]);
    assert!(events(&initial, &next).is_empty());
}

#[test]
fn battery_temperature_warns_above_sixty() {
    let initial = state(&[("battery:0", "temperature", "60")]);
    let next = state(&[("battery:0", "temperature", "61")]);
    let frame = only(&initial, &next);
    assert!(
            frame.contains(
                "\"event\":\"temperature_warning\",\"data\":{\"component\":\"battery:0\",\"temperature\":61}"
            ),
            "{frame}"
        );
}

#[test]
fn engine_temperature_warns_above_eighty() {
    let initial = state(&[("engine-ecu", "temperature", "80")]);
    let next = state(&[("engine-ecu", "temperature", "81")]);
    let frame = only(&initial, &next);
    assert!(
            frame.contains(
                "\"event\":\"temperature_warning\",\"data\":{\"component\":\"engine-ecu\",\"temperature\":81}"
            ),
            "{frame}"
        );
}

#[test]
fn cb_battery_critical_needs_no_present_flag() {
    let initial = state(&[("cb-battery", "charge", "11")]);
    let next = state(&[("cb-battery", "charge", "10")]);
    let frame = only(&initial, &next);
    assert!(
        frame.contains(
            "\"event\":\"cb_battery_critical\",\"data\":{\"battery\":\"cb-battery\",\"charge\":10}"
        ),
        "{frame}"
    );
}

#[test]
fn power_state_change_carries_from_and_to() {
    let initial = state(&[("power-manager", "state", "active")]);
    let next = state(&[("power-manager", "state", "standby")]);
    let frame = only(&initial, &next);
    assert!(
        frame.contains(
            "\"event\":\"power_state_change\",\"data\":{\"from\":\"active\",\"to\":\"standby\"}"
        ),
        "{frame}"
    );
}

#[test]
fn nrf_reset_formats_reason_as_hex_and_reads_the_count() {
    let initial = state(&[
        ("power-manager", "nrf-reset-reason", "0"),
        ("power-manager", "nrf-reset-count", "0"),
    ]);
    let next = state(&[
        ("power-manager", "nrf-reset-reason", "16"),
        ("power-manager", "nrf-reset-count", "3"),
    ]);
    let frame = only(&initial, &next);
    assert!(
        frame.contains("\"event\":\"nrf_reset\",\"data\":{\"reason\":\"0x10\",\"count\":3}"),
        "{frame}"
    );
}

#[test]
fn handlebar_and_seatbox_locks_report_separate_events() {
    let initial = state(&[
        ("vehicle", "handlebar:lock-sensor", "unlocked"),
        ("vehicle", "seatbox:lock", "closed"),
    ]);
    let next = state(&[
        ("vehicle", "handlebar:lock-sensor", "locked"),
        ("vehicle", "seatbox:lock", "open"),
    ]);
    let frames = events(&initial, &next);
    assert_eq!(frames.len(), 2, "{frames:?}");
    assert!(
            frames[0].contains(
                "\"event\":\"lock_state_change\",\"data\":{\"lock\":\"handlebar\",\"state\":\"locked\"}"
            ),
            "{}",
            frames[0]
        );
    assert!(
        frames[1].contains(
            "\"event\":\"lock_state_change\",\"data\":{\"lock\":\"seatbox\",\"state\":\"open\"}"
        ),
        "{}",
        frames[1]
    );
}

#[test]
fn ota_status_change_carries_from_and_to() {
    let initial = state(&[("ota", "status", "idle")]);
    let next = state(&[("ota", "status", "downloading")]);
    let frame = only(&initial, &next);
    assert!(
        frame.contains(
            "\"event\":\"ota_status_change\",\"data\":{\"from\":\"idle\",\"to\":\"downloading\"}"
        ),
        "{frame}"
    );
}

#[test]
fn alarm_status_and_active_are_separate_detectors() {
    let initial = state(&[
        ("alarm", "status", "armed"),
        ("alarm", "alarm-active", "false"),
    ]);
    let next = state(&[
        ("alarm", "status", "triggered"),
        ("alarm", "alarm-active", "true"),
    ]);
    let frames = events(&initial, &next);
    assert_eq!(frames.len(), 2, "{frames:?}");
    assert!(
        frames[0].contains(
            "\"event\":\"alarm_state_change\",\"data\":{\"from\":\"armed\",\"to\":\"triggered\"}"
        ),
        "{}",
        frames[0]
    );
    assert!(
        frames[1].contains("\"event\":\"alarm_triggered\",\"data\":{\"active\":\"true\"}"),
        "{}",
        frames[1]
    );
}

#[test]
fn rejected_config_update_never_journals_secret_values() {
    struct Capture(Vec<String>);
    impl CloudLink for Capture {
        fn connect(&mut self, _: &str) -> Result<(), crate::device::LinkError> {
            Ok(())
        }
        fn send(&mut self, frame: &str) -> Result<(), crate::device::LinkError> {
            self.0.push(frame.to_string());
            Ok(())
        }
        fn recv(&mut self) -> Result<Option<String>, crate::device::LinkError> {
            Ok(None)
        }
        fn close(&mut self) {}
    }
    let dir = std::env::temp_dir().join(format!(
        "scootie-uplink-unit-cfg-{}",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&dir);
    let socket = dir.join("bus.sock");
    let broker = scootie_bus::broker::Broker::new(
        scootie_bus::settings::Schema::load(),
        dir.join("settings.toml"),
    );
    broker.seed_settings().unwrap();
    let listener = scootie_bus::broker::bind(&socket).unwrap();
    let broker = std::sync::Arc::new(broker);
    std::thread::spawn(move || {
        let _ = scootie_bus::broker::serve(broker, listener);
    });
    let mut bus = Client::connect(&socket).unwrap();
    let mut svc = Service::new(ServiceConfig::default());
    svc.conn = Conn::Connected;
    let mut link = Capture(Vec::new());
    let update = r#"{"type":"config_update","deltas":{"environment":"development","scooter.token":"secret"},"restart":true}"#;
    svc.on_frame(&mut bus, &mut link, update);
    assert!(svc
        .journal()
        .iter()
        .any(|line| line.starts_with("config-update:rejected deltas=2 restart=true@")));
    assert!(!svc.journal().iter().any(|line| line.contains("secret")));
    let _ = std::fs::remove_dir_all(&dir);
}
