use super::*;
use scootie_bus::client::Client;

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
    use scootie_bus::broker::Val;
    use scootie_bus::state_keys_capnp::StateKey;
    use scootie_bus::traits::{MirrorMeta, QueueBus, StateBus, StatusBus};
    use scootie_bus::BusError;

    struct NoopBus;
    impl StatusBus for NoopBus {
        fn status(&mut self) -> Result<(bool, u32), BusError> {
            Ok((true, 0))
        }
    }
    impl StateBus for NoopBus {
        fn state_get(
            &mut self,
            _: StateKey,
        ) -> Result<std::collections::BTreeMap<String, Val>, BusError> {
            Ok(std::collections::BTreeMap::new())
        }
        fn state_push(
            &mut self,
            _: StateKey,
            _: &[(String, Val)],
        ) -> Result<Vec<String>, BusError> {
            Ok(Vec::new())
        }
    }
    impl QueueBus for NoopBus {
        fn queue_send(&mut self, _: &str, _: &[u8]) -> Result<(), BusError> {
            Ok(())
        }
        fn queue_receive(&mut self, _: &str, _: u64) -> Result<Option<Vec<u8>>, BusError> {
            Ok(None)
        }
        fn queue_try_receive(&mut self, _: &str) -> Result<Option<Vec<u8>>, BusError> {
            Ok(None)
        }
    }
    impl MirrorMeta for NoopBus {}

    struct Link {
        fail: bool,
        sent: usize,
        closes: usize,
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
        fn close(&mut self) {
            self.closes += 1;
        }
    }
    let mut bus = NoopBus;
    let mut svc = Service::new(ServiceConfig::default());
    svc.conn = Conn::Connected;
    svc.topic_event("events:faults", b"+\t42\tengine");
    let mut link = Link {
        fail: true,
        sent: 0,
        closes: 0,
    };
    svc.flush_events(&mut bus, &mut link);
    assert!(!svc.connected());
    assert_eq!(link.closes, 1);
    assert_eq!(svc.event_buffer.len(), 1);
    assert_eq!(svc.stats.events_sent, 0);
    link.fail = false;
    svc.conn = Conn::Connected;
    svc.flush_events(&mut bus, &mut link);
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
    let dir = std::env::temp_dir().join(format!("scootie-uplink-unit-cfg-{}", std::process::id()));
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

#[test]
fn mirrored_client_generation_skip_avoids_redundant_collects_and_picks_up_updates() {
    use scootie_bus::broker::Hash;
    use scootie_bus::{
        BrokerStatus, BusError, DisconnectPolicy, MirrorMeta, MirroredClient, QueueBus, StateBus,
        StatusBus, StopHandle,
    };
    use std::collections::BTreeSet;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    struct Link {
        sent: Vec<String>,
        inbound: Vec<String>,
    }
    impl CloudLink for Link {
        fn connect(&mut self, _: &str) -> Result<(), crate::device::LinkError> {
            Ok(())
        }
        fn send(&mut self, frame: &str) -> Result<(), crate::device::LinkError> {
            self.sent.push(frame.to_string());
            Ok(())
        }
        fn recv(&mut self) -> Result<Option<String>, crate::device::LinkError> {
            Ok(if self.inbound.is_empty() {
                None
            } else {
                Some(self.inbound.remove(0))
            })
        }
        fn close(&mut self) {}
    }

    struct CountingBus<B> {
        inner: B,
        state_gets: usize,
    }
    impl<B: StatusBus> StatusBus for CountingBus<B> {
        fn status(&mut self) -> Result<BrokerStatus, BusError> {
            self.inner.status()
        }
    }
    impl<B: StateBus> StateBus for CountingBus<B> {
        fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError> {
            self.state_gets += 1;
            self.inner.state_get(key)
        }
        fn state_push(
            &mut self,
            key: StateKey,
            fields: &[(String, Val)],
        ) -> Result<Vec<String>, BusError> {
            self.inner.state_push(key, fields)
        }
    }
    impl<B: QueueBus> QueueBus for CountingBus<B> {
        fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError> {
            self.inner.queue_send(queue, payload)
        }
        fn queue_receive(
            &mut self,
            queue: &str,
            deadline_ms: u64,
        ) -> Result<Option<Vec<u8>>, BusError> {
            self.inner.queue_receive(queue, deadline_ms)
        }
        fn queue_try_receive(&mut self, queue: &str) -> Result<Option<Vec<u8>>, BusError> {
            self.inner.queue_try_receive(queue)
        }
    }
    impl<B: MirrorMeta> MirrorMeta for CountingBus<B> {
        fn take_dirty_states(&mut self) -> Option<BTreeSet<StateKey>> {
            self.inner.take_dirty_states()
        }
        fn mirror_generation(&self) -> u64 {
            self.inner.mirror_generation()
        }
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-uplink-mirror-gen-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let broker = scootie_bus::broker::Broker::new(
        scootie_bus::settings::Schema::load(),
        dir.join("settings.toml"),
    );
    broker.seed_settings().unwrap();
    let listener = scootie_bus::broker::bind(&socket).unwrap();
    let broker = Arc::new(broker);
    std::thread::spawn(move || {
        let _ = scootie_bus::broker::serve(broker, listener);
    });

    let mut writer = Client::connect(&socket).unwrap();
    writer
        .state_push(
            StateKey::PowerManager,
            &[("state".into(), Val::Text("active".into()))],
        )
        .unwrap();

    let stop = StopHandle::new().unwrap();
    let mirrored = MirroredClient::builder(bus::mirror_spec())
        .disconnect_policy(DisconnectPolicy::FallbackToClient)
        .stop(stop)
        .connect(&socket)
        .unwrap();
    assert!(mirrored.is_mirror_connected());

    let mut bus = CountingBus {
        inner: mirrored,
        state_gets: 0,
    };
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://127.0.0.1:1".into(),
        identifier: "V1".into(),
        token: "t".into(),
        ..ServiceConfig::default()
    });
    let mut link = Link {
        sent: Vec::new(),
        inbound: Vec::new(),
    };

    let wait_field = |mirror: &scootie_bus::StateMirror, key: StateKey, field: &str, want: &str| {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while mirror.get_field(key, field).as_deref() != Some(want) {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(
                !left.is_zero(),
                "mirror did not observe {key:?}[{field}]={want:?}; got {:?}",
                mirror.get_field(key, field)
            );
            let g = mirror.generation();
            mirror.wait_change(g, left);
        }
    };

    svc.start(&mut bus).unwrap();
    svc.advance_to(0, &mut bus, &mut link);
    link.inbound
        .push(r#"{"type":"auth_response","status":"success"}"#.to_string());
    svc.pump(&mut bus, &mut link);
    assert!(svc.connected());

    // Wait for both `publish_status(true)` writes to land in the mirror, then
    // run one pump so `last_polled_gen` matches the settled mirror generation.
    wait_field(
        bus.inner.mirror(),
        StateKey::RemoteAccess,
        bus::F_UPLINK,
        "connected",
    );
    wait_field(
        bus.inner.mirror(),
        StateKey::Internet,
        bus::F_UNU_CLOUD,
        "connected",
    );
    svc.pump(&mut bus, &mut link);

    let gets_settled = bus.state_gets;
    // Repeated idle pumps with unchanged generation must skip collect() completely.
    for _ in 0..20 {
        svc.pump(&mut bus, &mut link);
    }
    assert_eq!(
        bus.state_gets, gets_settled,
        "idle pumps must skip collect() when mirror generation is unchanged"
    );

    // Topic events still flush immediately even when collect() is skipped.
    let sent_before_topic = link.sent.len();
    svc.topic_event("events:faults", b"+\t7\tengine");
    svc.pump(&mut bus, &mut link);
    assert_eq!(bus.state_gets, gets_settled);
    assert_eq!(link.sent.len(), sent_before_topic + 1);
    assert!(link.sent.last().unwrap().contains("\"event\":\"fault\""));

    // Updating a watched key advances the mirror generation -> next pump collects
    // immediately and emits the state-change event.
    let gen_before_update = bus.inner.generation();
    writer
        .state_push(
            StateKey::PowerManager,
            &[("state".into(), Val::Text("standby".into()))],
        )
        .unwrap();
    let gen_after_update = bus
        .inner
        .wait_change(gen_before_update, Duration::from_secs(2));
    assert_ne!(gen_after_update, gen_before_update);

    svc.pump(&mut bus, &mut link);
    assert_eq!(
        bus.state_gets,
        gets_settled + bus::COLLECTED.len(),
        "generation advance should trigger exactly one collect() pass"
    );
    assert!(
        link.sent
            .iter()
            .any(|f| f.contains("\"event\":\"power_state_change\"")
                && f.contains("\"to\":\"standby\"")),
        "expected power_state_change event, got: {:?}",
        link.sent
    );

    // Subsequent idle pump skips collect() again.
    let gets_after_update = bus.state_gets;
    svc.pump(&mut bus, &mut link);
    assert_eq!(bus.state_gets, gets_after_update);

    bus.inner.stop();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn outbound_frames_use_wall_clock_utc_timestamps_while_timers_stay_monotonic() {
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Link {
        sent: Vec<String>,
        inbound: Vec<String>,
    }
    impl CloudLink for Link {
        fn connect(&mut self, _: &str) -> Result<(), crate::device::LinkError> {
            Ok(())
        }
        fn send(&mut self, frame: &str) -> Result<(), crate::device::LinkError> {
            self.sent.push(frame.to_string());
            Ok(())
        }
        fn recv(&mut self) -> Result<Option<String>, crate::device::LinkError> {
            Ok(if self.inbound.is_empty() {
                None
            } else {
                Some(self.inbound.remove(0))
            })
        }
        fn close(&mut self) {}
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-uplink-wall-ts-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let broker = scootie_bus::broker::Broker::new(
        scootie_bus::settings::Schema::load(),
        dir.join("settings.toml"),
    );
    broker.seed_settings().unwrap();
    let listener = scootie_bus::broker::bind(&socket).unwrap();
    let broker = Arc::new(broker);
    std::thread::spawn(move || {
        let _ = scootie_bus::broker::serve(broker, listener);
    });

    let mut bus = Client::connect(&socket).unwrap();
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://127.0.0.1:1".into(),
        identifier: "V1".into(),
        token: "t".into(),
        keepalive_ms: 5_000,
        ..ServiceConfig::default()
    });
    let mut link = Link {
        sent: Vec::new(),
        inbound: Vec::new(),
    };

    // 2026-04-12T16:00:00.000Z in Unix epoch milliseconds, while monotonic `now` starts at 0.
    let wall_2026_ms: u64 = 1_776_009_600_000;
    svc.set_wall_ms(wall_2026_ms);
    svc.start(&mut bus).unwrap();

    svc.advance_to(0, &mut bus, &mut link);
    link.inbound
        .push(r#"{"type":"auth_response","status":"success"}"#.to_string());
    link.inbound
        .push(r#"{"type":"command","request_id":"req-1","command":"ping"}"#.to_string());
    svc.topic_event("events:faults", b"+\t10\tengine");
    svc.pump(&mut bus, &mut link);

    // Advance monotonic clock to keepalive deadline (5_000 ms) and advance wall clock by 5 s.
    svc.set_wall_ms(wall_2026_ms + 5_000);
    svc.advance_to(5_000, &mut bus, &mut link);

    assert!(
        link.sent.len() >= 5,
        "expected auth, state, event, command_response, keepalive; got: {:?}",
        link.sent
    );
    for frame in &link.sent {
        assert!(
            frame.contains("\"timestamp\":\"2026-04-12T16:00:"),
            "frame must carry real 2026 UTC timestamp, not 1970-01-01: {frame}"
        );
        assert!(
            !frame.contains("1970-01-01"),
            "frame leaked 1970 epoch timestamp: {frame}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn subsample_handles_odd_and_even_lengths_without_duplicating_endpoint() {
    let make = |n: usize| -> Vec<Buffered> {
        (0..n)
            .map(|i| Buffered {
                data: Json::str(i.to_string()),
                ts: format!("t{i}"),
            })
            .collect()
    };
    let labels =
        |items: &[Buffered]| -> Vec<String> { items.iter().map(|b| b.ts.clone()).collect() };

    let odd = subsample(make(5));
    assert_eq!(labels(&odd), vec!["t0", "t2", "t4"]);

    let even = subsample(make(6));
    assert_eq!(labels(&even), vec!["t0", "t2", "t4", "t5"]);

    let three = subsample(make(3));
    assert_eq!(labels(&three), vec!["t0", "t2"]);

    let four = subsample(make(4));
    assert_eq!(labels(&four), vec!["t0", "t2", "t3"]);
}

#[test]
fn flush_buffered_retains_buffer_and_disconnects_on_send_error() {
    use crate::device::LinkError;
    use scootie_bus::client::Client;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct FailAfterLink {
        fail_on_send: usize,
        sends: usize,
        closes: usize,
        inbound: Vec<String>,
    }
    impl CloudLink for FailAfterLink {
        fn connect(&mut self, _: &str) -> Result<(), LinkError> {
            Ok(())
        }
        fn send(&mut self, _frame: &str) -> Result<(), LinkError> {
            self.sends += 1;
            if self.sends == self.fail_on_send {
                return Err(LinkError::Io("broken pipe".into()));
            }
            Ok(())
        }
        fn recv(&mut self) -> Result<Option<String>, LinkError> {
            Ok(if self.inbound.is_empty() {
                None
            } else {
                Some(self.inbound.remove(0))
            })
        }
        fn close(&mut self) {
            self.closes += 1;
        }
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-uplink-flush-buf-err-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let broker = scootie_bus::broker::Broker::new(
        scootie_bus::settings::Schema::load(),
        dir.join("settings.toml"),
    );
    broker.seed_settings().unwrap();
    let listener = scootie_bus::broker::bind(&socket).unwrap();
    let broker = Arc::new(broker);
    std::thread::spawn(move || {
        let _ = scootie_bus::broker::serve(broker, listener);
    });

    let mut bus = Client::connect(&socket).unwrap();
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://127.0.0.1:1".into(),
        identifier: "V1".into(),
        token: "t".into(),
        ..ServiceConfig::default()
    });
    svc.start(&mut bus).unwrap();
    // Buffer two offline snapshots before connecting.
    svc.buffer_snapshot(Json::obj().set("seq", Json::str("1")));
    svc.buffer_snapshot(Json::obj().set("seq", Json::str("2")));
    assert_eq!(svc.buffer.len(), 2);

    // Send 1 = auth (ok), Send 2 = initial state snapshot (ok), Send 3 = telemetry_batch (fail!).
    let mut link = FailAfterLink {
        fail_on_send: 3,
        sends: 0,
        closes: 0,
        inbound: vec![r#"{"type":"auth_response","status":"success"}"#.into()],
    };
    svc.advance_to(0, &mut bus, &mut link);
    svc.pump(&mut bus, &mut link);

    assert!(
        !svc.connected(),
        "failed telemetry_batch send must transition to disconnected"
    );
    assert_eq!(
        svc.buffer.len(),
        2,
        "offline buffer must be retained when batch send fails"
    );
    assert!(link.closes >= 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn flush_does_not_advance_baseline_and_disconnects_on_send_error() {
    use crate::device::LinkError;
    use scootie_bus::broker::Val;
    use scootie_bus::client::Client;
    use scootie_bus::state_keys_capnp::StateKey;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct FailAfterLink {
        fail_on_send: usize,
        sends: usize,
        closes: usize,
        inbound: Vec<String>,
    }
    impl CloudLink for FailAfterLink {
        fn connect(&mut self, _: &str) -> Result<(), LinkError> {
            Ok(())
        }
        fn send(&mut self, _frame: &str) -> Result<(), LinkError> {
            self.sends += 1;
            if self.sends == self.fail_on_send {
                return Err(LinkError::Io("connection reset".into()));
            }
            Ok(())
        }
        fn recv(&mut self) -> Result<Option<String>, LinkError> {
            Ok(if self.inbound.is_empty() {
                None
            } else {
                Some(self.inbound.remove(0))
            })
        }
        fn close(&mut self) {
            self.closes += 1;
        }
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-uplink-flush-err-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let broker = scootie_bus::broker::Broker::new(
        scootie_bus::settings::Schema::load(),
        dir.join("settings.toml"),
    );
    broker.seed_settings().unwrap();
    let listener = scootie_bus::broker::bind(&socket).unwrap();
    let broker = Arc::new(broker);
    std::thread::spawn(move || {
        let _ = scootie_bus::broker::serve(broker, listener);
    });

    let mut bus = Client::connect(&socket).unwrap();
    bus.state_push(
        StateKey::Vehicle,
        &[("state".into(), Val::Text("parked".into()))],
    )
    .unwrap();
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://127.0.0.1:1".into(),
        identifier: "V1".into(),
        token: "t".into(),
        ..ServiceConfig::default()
    });
    svc.start(&mut bus).unwrap();

    // Send 1 = auth (ok), Send 2 = initial full state (ok), Send 3 = delta (fail!).
    let mut link = FailAfterLink {
        fail_on_send: 3,
        sends: 0,
        closes: 0,
        inbound: vec![r#"{"type":"auth_response","status":"success"}"#.into()],
    };
    svc.advance_to(0, &mut bus, &mut link);
    svc.pump(&mut bus, &mut link);
    assert!(svc.connected());
    assert_eq!(svc.flushes_since_full, 0);
    let prev_vehicle_state = svc.last_vehicle_state.clone();

    // Mutate battery charge so a delta flush runs, and fail that send.
    bus.state_push(
        StateKey::Battery0,
        &[("charge".into(), Val::Text("77".into()))],
    )
    .unwrap();
    svc.flush(&mut bus, &mut link, false);

    assert!(!svc.connected(), "failed delta send must disconnect");
    assert!(
        svc.sent_flat.is_none(),
        "sent_flat must be cleared on disconnect"
    );
    assert_eq!(svc.flushes_since_full, 0);
    assert_eq!(svc.last_vehicle_state, prev_vehicle_state);
    assert!(link.closes >= 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cold_offline_boot_buffers_periodic_snapshots_before_first_connect() {
    use crate::device::LinkError;
    use scootie_bus::broker::Val;
    use scootie_bus::client::Client;
    use scootie_bus::state_keys_capnp::StateKey;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct OfflineThenOnlineLink {
        online: bool,
        sent: Vec<String>,
        inbound: Vec<String>,
    }
    impl CloudLink for OfflineThenOnlineLink {
        fn connect(&mut self, _: &str) -> Result<(), LinkError> {
            if self.online {
                Ok(())
            } else {
                Err(LinkError::Offline("offline".into()))
            }
        }
        fn send(&mut self, frame: &str) -> Result<(), LinkError> {
            self.sent.push(frame.to_string());
            Ok(())
        }
        fn recv(&mut self) -> Result<Option<String>, LinkError> {
            Ok(if self.inbound.is_empty() {
                None
            } else {
                Some(self.inbound.remove(0))
            })
        }
        fn close(&mut self) {}
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-uplink-cold-offline-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let broker = scootie_bus::broker::Broker::new(
        scootie_bus::settings::Schema::load(),
        dir.join("settings.toml"),
    );
    broker.seed_settings().unwrap();
    let listener = scootie_bus::broker::bind(&socket).unwrap();
    let broker = Arc::new(broker);
    std::thread::spawn(move || {
        let _ = scootie_bus::broker::serve(broker, listener);
    });

    let mut bus = Client::connect(&socket).unwrap();
    bus.state_push(
        StateKey::Vehicle,
        &[("state".into(), Val::Text("parked".into()))],
    )
    .unwrap();

    let mut cfg = ServiceConfig {
        server_url: "ws://127.0.0.1:1".into(),
        identifier: "V1".into(),
        token: "t".into(),
        transmit_ms: 10_000,
        ..ServiceConfig::default()
    };
    cfg.reconnect_initial_ms = 60_000;
    let mut svc = Service::new(cfg);
    svc.start(&mut bus).unwrap();

    let mut link = OfflineThenOnlineLink {
        online: false,
        sent: Vec::new(),
        inbound: Vec::new(),
    };
    svc.advance_to(0, &mut bus, &mut link);
    assert!(!svc.connected());
    assert_eq!(svc.buffer.len(), 0);

    // Advance across two periodic intervals without ever having connected.
    svc.advance_to(10_000, &mut bus, &mut link);
    svc.advance_to(20_000, &mut bus, &mut link);
    assert_eq!(
        svc.buffer.len(),
        2,
        "cold offline boot must buffer periodic snapshots"
    );

    // When connectivity arrives, the buffered snapshots flush as a telemetry_batch.
    link.online = true;
    link.inbound
        .push(r#"{"type":"auth_response","status":"success"}"#.into());
    svc.advance_to(60_000, &mut bus, &mut link);
    svc.pump(&mut bus, &mut link);
    assert!(svc.connected());
    assert!(svc.buffer.is_empty());
    assert!(
        link.sent.iter().any(|f| f.contains("\"telemetry_batch\"")),
        "expected telemetry_batch frame, got {:?}",
        link.sent
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn send_errors_disconnect_on_keepalive_events_and_command_responses() {
    use crate::device::LinkError;
    use scootie_bus::client::Client;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct ScriptedFailLink {
        fail_send: bool,
        sends: usize,
        closes: usize,
        inbound: Vec<String>,
    }
    impl CloudLink for ScriptedFailLink {
        fn connect(&mut self, _: &str) -> Result<(), LinkError> {
            Ok(())
        }
        fn send(&mut self, _frame: &str) -> Result<(), LinkError> {
            self.sends += 1;
            if self.fail_send {
                return Err(LinkError::Io("broken pipe".into()));
            }
            Ok(())
        }
        fn recv(&mut self) -> Result<Option<String>, LinkError> {
            Ok(if self.inbound.is_empty() {
                None
            } else {
                Some(self.inbound.remove(0))
            })
        }
        fn close(&mut self) {
            self.closes += 1;
        }
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-uplink-send-errs-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let broker = scootie_bus::broker::Broker::new(
        scootie_bus::settings::Schema::load(),
        dir.join("settings.toml"),
    );
    broker.seed_settings().unwrap();
    let listener = scootie_bus::broker::bind(&socket).unwrap();
    let broker = Arc::new(broker);
    std::thread::spawn(move || {
        let _ = scootie_bus::broker::serve(broker, listener);
    });
    let mut bus = Client::connect(&socket).unwrap();

    let connect_svc = |bus: &mut Client| -> (Service, ScriptedFailLink) {
        let mut svc = Service::new(ServiceConfig {
            server_url: "ws://127.0.0.1:1".into(),
            identifier: "V1".into(),
            token: "t".into(),
            keepalive_ms: 5_000,
            transmit_ms: 60_000,
            ..ServiceConfig::default()
        });
        svc.start(bus).unwrap();
        let mut link = ScriptedFailLink {
            fail_send: false,
            sends: 0,
            closes: 0,
            inbound: vec![r#"{"type":"auth_response","status":"success"}"#.into()],
        };
        svc.advance_to(0, bus, &mut link);
        svc.pump(bus, &mut link);
        assert!(svc.connected());
        (svc, link)
    };

    // 1. Keepalive send failure disconnects without logging keepalive-sent or rearming.
    {
        let (mut svc, mut link) = connect_svc(&mut bus);
        link.fail_send = true;
        svc.advance_to(5_000, &mut bus, &mut link);
        assert!(!svc.connected());
        assert!(svc.next_keepalive_at.is_none());
        assert!(!svc.journal.iter().any(|j| j.starts_with("keepalive-sent")));
        assert!(link.closes >= 1);
    }

    // 2. Event send failure disconnects and retains the failed event at the front.
    {
        let (mut svc, mut link) = connect_svc(&mut bus);
        svc.topic_event("events:faults", b"+\t42\tvehicle");
        svc.topic_event("events:faults", b"-\t42\tvehicle");
        assert_eq!(svc.event_buffer.len(), 2);
        let first = svc.event_buffer[0].clone();
        link.fail_send = true;
        svc.pump(&mut bus, &mut link);
        assert!(!svc.connected());
        assert_eq!(svc.event_buffer.len(), 2);
        assert_eq!(svc.event_buffer[0], first);
    }

    // 3. `get_state` state-frame send failure disconnects and bails before command_response.
    {
        let (mut svc, mut link) = connect_svc(&mut bus);
        let sends_before = link.sends;
        link.fail_send = true;
        link.inbound
            .push(r#"{"type":"command","request_id":"req-1","command":"get_state"}"#.into());
        svc.pump(&mut bus, &mut link);
        assert!(!svc.connected());
        assert_eq!(
            link.sends,
            sends_before + 1,
            "get_state must bail without attempting command_response after state send fails"
        );
    }

    // 4. `ping` response send failure disconnects.
    {
        let (mut svc, mut link) = connect_svc(&mut bus);
        link.fail_send = true;
        link.inbound
            .push(r#"{"type":"command","request_id":"req-2","command":"ping"}"#.into());
        svc.pump(&mut bus, &mut link);
        assert!(!svc.connected());
    }

    // 5. `ConfigUpdate` rejection send failure disconnects.
    {
        let (mut svc, mut link) = connect_svc(&mut bus);
        link.fail_send = true;
        link.inbound
            .push(r#"{"type":"config_update","deltas":{},"restart":false}"#.into());
        svc.pump(&mut bus, &mut link);
        assert!(!svc.connected());
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn offline_pump_buffers_state_events_and_chunked_batch_preserves_unsent_tail() {
    use crate::device::LinkError;
    use scootie_bus::client::Client;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct ChunkLink {
        online: bool,
        fail_after: Option<usize>,
        sent: Vec<String>,
        inbound: Vec<String>,
    }
    impl CloudLink for ChunkLink {
        fn connect(&mut self, _: &str) -> Result<(), LinkError> {
            if self.online {
                Ok(())
            } else {
                Err(LinkError::Offline("offline".into()))
            }
        }
        fn send(&mut self, frame: &str) -> Result<(), LinkError> {
            if let Some(limit) = self.fail_after {
                if self.sent.len() >= limit {
                    return Err(LinkError::Io("broken pipe".into()));
                }
            }
            self.sent.push(frame.to_string());
            Ok(())
        }
        fn recv(&mut self) -> Result<Option<String>, LinkError> {
            if self.inbound.is_empty() {
                Ok(None)
            } else {
                Ok(Some(self.inbound.remove(0)))
            }
        }
        fn close(&mut self) {}
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("scootie-uplink-offline-ev-{nanos}"));
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("bus.sock");
    let broker = Arc::new(scootie_bus::broker::Broker::new_in_memory(
        scootie_bus::settings::Schema::load(),
    ));
    broker.seed_settings().unwrap();
    let listener = scootie_bus::broker::bind(&sock).unwrap();
    std::thread::spawn(move || {
        let _ = scootie_bus::broker::serve(broker, listener);
    });
    let mut bus = Client::connect(&sock).unwrap();
    bus.state_push(
        StateKey::PowerManager,
        &[("state".into(), Val::Text("running".into()))],
    )
    .unwrap();

    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://127.0.0.1:1".into(),
        identifier: "V1".into(),
        token: "t".into(),
        ..ServiceConfig::default()
    });
    svc.start(&mut bus).unwrap();

    let mut link = ChunkLink {
        online: false,
        fail_after: None,
        sent: Vec::new(),
        inbound: Vec::new(),
    };
    svc.advance_to(0, &mut bus, &mut link);
    assert!(!svc.connected());

    // Change power-manager state while offline -> pump() must capture the event.
    bus.state_push(
        StateKey::PowerManager,
        &[("state".into(), Val::Text("pre-suspend".into()))],
    )
    .unwrap();
    svc.pump(&mut bus, &mut link);
    assert_eq!(
        svc.event_buffer.len(),
        1,
        "offline state transition must be captured in event_buffer"
    );

    // Queue 120 offline snapshots -> flush_buffered chunks (<= 50 each) and preserves unsent tail.
    for i in 0..120 {
        svc.buffer_snapshot(serde_json::json!({ "seq": i }));
    }
    assert_eq!(svc.buffer.len(), 120);

    // Connect: allow auth (1) + state (1) + first batch chunk of 50 (1) = 3 sends, then fail 4th.
    link.online = true;
    link.fail_after = Some(3);
    link.inbound
        .push(r#"{"type":"auth_response","status":"success"}"#.into());
    svc.advance_to(10_000, &mut bus, &mut link);
    svc.pump(&mut bus, &mut link);
    assert!(!svc.connected());
    assert_eq!(
        svc.buffer.len(),
        70,
        "first chunk of 50 must be drained and remaining 70 preserved on disconnect"
    );

    // Reconnect without failure -> remaining 70 snapshots + offline event replay completely.
    link.fail_after = None;
    link.sent.clear();
    link.inbound
        .push(r#"{"type":"auth_response","status":"success"}"#.into());
    svc.advance_to(30_000, &mut bus, &mut link);
    svc.pump(&mut bus, &mut link);
    assert!(svc.connected());
    assert!(svc.buffer.is_empty());
    assert!(svc.event_buffer.is_empty());
    let batch_frames = link
        .sent
        .iter()
        .filter(|f| f.contains("\"telemetry_batch\""))
        .count();
    assert_eq!(batch_frames, 2, "70 snapshots must chunk into 50 + 20");
    assert!(
        link.sent
            .iter()
            .any(|f| f.contains("\"power_state_change\"")),
        "offline event must replay after reconnect"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
