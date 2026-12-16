use super::*;
use scootie_bus::client::Client;

fn frame_text(frame: Frame) -> String {
    match frame {
        Frame::Text(text) => text,
        Frame::Binary(bytes) => format!("<binary:{}>", bytes.len()),
    }
}

fn text_frame(text: impl Into<String>) -> Frame {
    Frame::Text(text.into())
}

#[derive(Default)]
struct TestLink {
    sent: Vec<Frame>,
    inbound: std::collections::VecDeque<Frame>,
    online: bool,
    fail_send: bool,
    connects: usize,
    starts: usize,
    started_urls: Vec<String>,
    connected_urls: Vec<String>,
    defer_start: bool,
    activate_on_recv: bool,
    closes: usize,
    stale: bool,
    inbound_activity: bool,
}

impl TestLink {
    fn new() -> TestLink {
        TestLink {
            online: true,
            ..TestLink::default()
        }
    }
    fn push_text(&mut self, text: impl Into<String>) {
        self.inbound.push_back(Frame::Text(text.into()));
    }
    fn push_binary(&mut self, bytes: Vec<u8>) {
        self.inbound.push_back(Frame::Binary(bytes));
    }
    fn binary_sent(&self) -> Vec<&[u8]> {
        self.sent
            .iter()
            .filter_map(|frame| match frame {
                Frame::Binary(bytes) => Some(bytes.as_slice()),
                Frame::Text(_) => None,
            })
            .collect()
    }
    fn text_sent(&self) -> Vec<&str> {
        self.sent
            .iter()
            .filter_map(|frame| match frame {
                Frame::Text(text) => Some(text.as_str()),
                Frame::Binary(_) => None,
            })
            .collect()
    }
}

impl CloudLink for TestLink {
    fn connect(&mut self, url: &str) -> Result<(), crate::device::LinkError> {
        self.connects += 1;
        self.connected_urls.push(url.to_string());
        if self.online {
            Ok(())
        } else {
            Err(crate::device::LinkError::Offline("offline".into()))
        }
    }
    fn start_connect(&mut self, url: &str) -> crate::device::ConnectPoll {
        self.starts += 1;
        self.started_urls.push(url.to_string());
        if self.defer_start {
            return crate::device::ConnectPoll::Pending;
        }
        match self.connect(url) {
            Ok(()) => crate::device::ConnectPoll::Ready,
            Err(e) => crate::device::ConnectPoll::Failed(e),
        }
    }
    fn send(&mut self, frame: Frame) -> Result<(), crate::device::LinkError> {
        if self.fail_send {
            return Err(crate::device::LinkError::Io("send failed".into()));
        }
        self.sent.push(frame);
        Ok(())
    }
    fn recv(&mut self) -> Result<Option<Frame>, crate::device::LinkError> {
        if self.activate_on_recv {
            self.activate_on_recv = false;
            self.inbound_activity = true;
        }
        Ok(self.inbound.pop_front())
    }
    fn take_inbound_activity(&mut self) -> bool {
        std::mem::take(&mut self.inbound_activity)
    }
    fn stale(&self, _timeout: std::time::Duration) -> bool {
        self.stale
    }
    fn close(&mut self) {
        self.closes += 1;
    }
}

struct MemBus {
    states: Vec<(StateKey, std::collections::BTreeMap<String, Val>)>,
    queued: Vec<(String, Vec<u8>)>,
    dirty: Option<std::collections::BTreeSet<StateKey>>,
    pushes: Vec<(StateKey, Vec<(String, Val)>)>,
    rpc_calls: Vec<(String, Vec<u8>, u64)>,
    rpc_result: Result<Vec<u8>, scootie_bus::BusError>,
    invokes: std::collections::VecDeque<scootie_bus::client::Invoke>,
    replies: Vec<(u64, Vec<u8>, String)>,
    registered: Vec<String>,
}

impl MemBus {
    fn new() -> MemBus {
        MemBus {
            states: Vec::new(),
            queued: Vec::new(),
            dirty: None,
            pushes: Vec::new(),
            rpc_calls: Vec::new(),
            rpc_result: Ok(b"{}".to_vec()),
            invokes: std::collections::VecDeque::new(),
            replies: Vec::new(),
            registered: Vec::new(),
        }
    }
    fn set(&mut self, key: StateKey, fields: &[(&str, &str)]) {
        let entry = match self.states.iter_mut().find(|(k, _)| *k == key) {
            Some((_, map)) => map,
            None => {
                self.states.push((key, std::collections::BTreeMap::new()));
                &mut self.states.last_mut().unwrap().1
            }
        };
        for (field, value) in fields {
            entry.insert((*field).to_string(), Val::Text((*value).to_string()));
        }
    }
}

impl scootie_bus::StatusBus for MemBus {
    fn status(&mut self) -> Result<(bool, u32), scootie_bus::BusError> {
        Ok((true, 0))
    }
}

impl scootie_bus::StateBus for MemBus {
    fn state_get(
        &mut self,
        key: StateKey,
    ) -> Result<std::collections::BTreeMap<String, Val>, scootie_bus::BusError> {
        Ok(self
            .states
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, map)| map.clone())
            .unwrap_or_default())
    }
    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, scootie_bus::BusError> {
        self.pushes.push((key, fields.to_vec()));
        let entry = match self.states.iter_mut().find(|(k, _)| *k == key) {
            Some((_, map)) => map,
            None => {
                self.states.push((key, std::collections::BTreeMap::new()));
                &mut self.states.last_mut().unwrap().1
            }
        };
        for (field, value) in fields {
            entry.insert(field.clone(), value.clone());
        }
        Ok(Vec::new())
    }
}

impl scootie_bus::QueueBus for MemBus {
    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), scootie_bus::BusError> {
        self.queued.push((queue.to_string(), payload.to_vec()));
        Ok(())
    }
    fn queue_receive(&mut self, _: &str, _: u64) -> Result<Option<Vec<u8>>, scootie_bus::BusError> {
        Ok(None)
    }
    fn queue_try_receive(&mut self, _: &str) -> Result<Option<Vec<u8>>, scootie_bus::BusError> {
        Ok(None)
    }
}

impl scootie_bus::MirrorMeta for MemBus {
    fn take_dirty_states(&mut self) -> Option<std::collections::BTreeSet<StateKey>> {
        self.dirty.take()
    }
}

impl scootie_bus::RpcBus for MemBus {
    fn rpc_call(
        &mut self,
        method: &str,
        payload: &[u8],
        deadline_ms: u64,
    ) -> Result<Vec<u8>, scootie_bus::BusError> {
        self.rpc_calls
            .push((method.to_string(), payload.to_vec(), deadline_ms));
        self.rpc_result.clone()
    }
    fn rpc_register(&mut self, method: &str) -> Result<(), scootie_bus::BusError> {
        self.registered.push(method.to_string());
        Ok(())
    }
    fn try_next_invoke(
        &mut self,
    ) -> Result<Option<scootie_bus::client::Invoke>, scootie_bus::BusError> {
        Ok(self.invokes.pop_front())
    }
    fn rpc_reply(
        &mut self,
        call_id: u64,
        payload: &[u8],
        error: &str,
    ) -> Result<(), scootie_bus::BusError> {
        self.replies
            .push((call_id, payload.to_vec(), error.to_string()));
        Ok(())
    }
}

fn v1_auth_response() -> Frame {
    Frame::Text(
        r#"{"type":"auth_response","status":"success","protocol_version":1,"encoding":"binary"}"#
            .into(),
    )
}

fn v0_auth_response() -> Frame {
    Frame::Text(r#"{"type":"auth_response","status":"success"}"#.into())
}

fn connect_service(svc: &mut Service, bus: &mut MemBus, link: &mut TestLink) {
    svc.start(bus).unwrap();
    svc.advance_to(0, bus, link);
    link.push_text(
        r#"{"type":"auth_response","status":"success","protocol_version":1,"encoding":"binary"}"#,
    );
    svc.pump(bus, link);
    assert!(svc.connected());
}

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
        .iter()
        .map(|event| format!("{{\"event\":\"{}\",\"data\":{}}}", event.name, event.data))
        .collect()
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
    use scootie_bus::traits::{MirrorMeta, QueueBus, RpcBus, StateBus, StatusBus};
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
    impl RpcBus for NoopBus {
        fn rpc_call(&mut self, _: &str, _: &[u8], _: u64) -> Result<Vec<u8>, BusError> {
            Ok(Vec::new())
        }
    }

    struct Link {
        fail: bool,
        sent: usize,
        closes: usize,
    }
    impl CloudLink for Link {
        fn connect(&mut self, _: &str) -> Result<(), crate::device::LinkError> {
            Ok(())
        }
        fn send(&mut self, _: Frame) -> Result<(), crate::device::LinkError> {
            if self.fail {
                Err(crate::device::LinkError::Io("offline".into()))
            } else {
                self.sent += 1;
                Ok(())
            }
        }
        fn recv(&mut self) -> Result<Option<Frame>, crate::device::LinkError> {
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
fn tiny_or_zero_event_queue_limits_still_have_a_finite_hard_cap() {
    for requested in [0, 1, 2, 1001] {
        let mut svc = Service::new(ServiceConfig {
            buffer_max: requested,
            ..ServiceConfig::default()
        });
        for code in 0..2100 {
            svc.topic_event("events:faults", format!("+\t{code}\tengine").as_bytes());
        }
        assert!(svc.event_buffer.len() <= requested.clamp(1, 1000));
        assert!(svc.event_buffer.iter().all(|event| event.id != 0));
        assert!(svc
            .event_buffer
            .windows(2)
            .all(|pair| pair[0].id < pair[1].id));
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
    assert_eq!(
        svc.event_buffer[0].data.get("code").and_then(Json::as_i64),
        Some(8)
    );
    assert_eq!(
        svc.event_buffer[1].data.get("code").and_then(Json::as_i64),
        Some(9)
    );
    assert_eq!(svc.event_buffer[0].id, 9);
    assert_eq!(svc.event_buffer[1].id, 10);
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
        fn send(&mut self, frame: Frame) -> Result<(), crate::device::LinkError> {
            self.0.push(frame_text(frame));
            Ok(())
        }
        fn recv(&mut self) -> Result<Option<Frame>, crate::device::LinkError> {
            Ok(None)
        }
        fn close(&mut self) {}
    }
    let dir =
        std::env::temp_dir().join(format!("scootie-telemetry-unit-cfg-{}", std::process::id()));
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
    svc.on_frame(&mut bus, &mut link, text_frame(update));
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
        BrokerStatus, BusError, DisconnectPolicy, MirrorMeta, MirroredClient, QueueBus, RpcBus,
        StateBus, StatusBus, StopHandle,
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
        fn send(&mut self, frame: Frame) -> Result<(), crate::device::LinkError> {
            self.sent.push(frame_text(frame));
            Ok(())
        }
        fn recv(&mut self) -> Result<Option<Frame>, crate::device::LinkError> {
            Ok(if self.inbound.is_empty() {
                None
            } else {
                Some(text_frame(self.inbound.remove(0)))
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
    impl<B: RpcBus> RpcBus for CountingBus<B> {
        fn rpc_call(
            &mut self,
            method: &str,
            payload: &[u8],
            deadline_ms: u64,
        ) -> Result<Vec<u8>, BusError> {
            self.inner.rpc_call(method, payload, deadline_ms)
        }
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-telemetry-mirror-gen-{}-{nanos}",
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
        fn send(&mut self, frame: Frame) -> Result<(), crate::device::LinkError> {
            self.sent.push(frame_text(frame));
            Ok(())
        }
        fn recv(&mut self) -> Result<Option<Frame>, crate::device::LinkError> {
            Ok(if self.inbound.is_empty() {
                None
            } else {
                Some(text_frame(self.inbound.remove(0)))
            })
        }
        fn close(&mut self) {}
    }

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-telemetry-wall-ts-{}-{nanos}",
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
fn v1_negotiation_switches_state_delta_command_and_keepalive_to_binary() {
    use crate::codec::{self, FrameType};
    let mut bus = MemBus::new();
    bus.set(StateKey::Vehicle, &[("state", "parked")]);
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://127.0.0.1:1".into(),
        identifier: "V1".into(),
        token: "t".into(),
        keepalive_ms: 1_000,
        ..ServiceConfig::default()
    });
    let mut link = TestLink::new();
    svc.start(&mut bus).unwrap();
    svc.advance_to(0, &mut bus, &mut link);
    let auth = link.text_sent().first().copied().unwrap().to_string();
    assert!(auth.contains("\"protocol_version\":1"), "{auth}");
    link.push_text(
        r#"{"type":"auth_response","status":"success","protocol_version":1,"encoding":"binary"}"#,
    );
    svc.pump(&mut bus, &mut link);
    assert!(svc.connected());
    assert_eq!(svc.negotiated_version, 1);

    let binaries = link.binary_sent();
    assert_eq!(binaries.len(), 1, "initial full state must be binary");
    let (env, inner) = codec::decode_frame(binaries[0]).unwrap();
    assert_eq!(env.frame_type, FrameType::State);
    let state = codec::decode_state(&inner).unwrap();
    assert!(state.hashes.iter().any(|hash| hash.name == "vehicle"
        && hash
            .fields
            .iter()
            .any(|field| field.key == "state" && field.value == "parked")));

    // A delta is sent as binary after a state change.
    bus.set(StateKey::Battery0, &[("charge", "77")]);
    svc.pump(&mut bus, &mut link);
    svc.advance_to(5_000, &mut bus, &mut link);
    let binaries = link.binary_sent();
    let (env, inner) = codec::decode_frame(binaries.last().unwrap()).unwrap();
    assert_eq!(env.frame_type, FrameType::Delta);
    let delta = codec::decode_delta(&inner).unwrap();
    assert!(delta.changes.iter().any(|hash| hash.name == "battery:0"
        && hash
            .fields
            .iter()
            .any(|field| field.key == "charge" && field.value == "77")));

    // Binary keepalive after the interval.
    svc.advance_to(6_000, &mut bus, &mut link);
    let binaries = link.binary_sent();
    let (env, inner) = codec::decode_frame(binaries.last().unwrap()).unwrap();
    assert_eq!(env.frame_type, FrameType::Keepalive);
    assert!(inner.is_empty());

    // Binary COMMAND -> binary COMMAND_RESPONSE.
    let command = codec::Command {
        request_id: "req-1".into(),
        command: "ping".into(),
        params_json: br#"{"x":1}"#.to_vec(),
    };
    let frame = codec::encode_frame(FrameType::Command, 0, 1, &codec::encode_command(&command));
    link.push_binary(frame);
    svc.pump(&mut bus, &mut link);
    let binaries = link.binary_sent();
    let (env, inner) = codec::decode_frame(binaries.last().unwrap()).unwrap();
    assert_eq!(env.frame_type, FrameType::CommandResponse);
    let response = codec::decode_command_response(&inner).unwrap();
    assert_eq!(response.request_id, "req-1");
    assert_eq!(response.status, "success");
}

#[test]
fn unsupported_protocol_version_falls_back_to_v0_for_the_process() {
    let mut bus = MemBus::new();
    bus.set(StateKey::Vehicle, &[("state", "parked")]);
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://127.0.0.1:1".into(),
        identifier: "V1".into(),
        token: "t".into(),
        reconnect_initial_ms: 100,
        ..ServiceConfig::default()
    });
    let mut link = TestLink::new();
    svc.start(&mut bus).unwrap();
    svc.advance_to(0, &mut bus, &mut link);
    assert!(link
        .text_sent()
        .first()
        .unwrap()
        .contains("\"protocol_version\":1"));
    link.push_text(
        r#"{"type":"auth_response","status":"error","error":"unsupported_protocol_version"}"#,
    );
    svc.pump(&mut bus, &mut link);
    assert!(!svc.connected());
    assert_eq!(svc.protocol_version, 0);
    assert_eq!(link.closes, 1);

    let retry_at = svc.next_attempt_at;
    svc.advance_to(retry_at, &mut bus, &mut link);
    let auths = link.text_sent();
    let auth = auths.last().copied().unwrap();
    assert!(auth.contains("\"protocol_version\":0"), "{auth}");
    link.push_text(r#"{"type":"auth_response","status":"success"}"#);
    svc.pump(&mut bus, &mut link);
    assert!(svc.connected());
    assert_eq!(svc.negotiated_version, 0);
    assert!(link
        .text_sent()
        .iter()
        .any(|frame| frame.contains("\"type\":\"state\"")));

    // The v0 fallback persists across later reconnects in this process.
    svc.on_disconnect(&mut bus, &mut link, "test reset");
    let retry_at = svc.next_attempt_at;
    svc.advance_to(retry_at, &mut bus, &mut link);
    assert!(link
        .text_sent()
        .last()
        .unwrap()
        .contains("\"protocol_version\":0"));
}

#[test]
fn offline_periods_do_not_buffer_or_replay_full_snapshot_batches() {
    use crate::codec::FrameType;
    let mut bus = MemBus::new();
    bus.set(StateKey::Vehicle, &[("state", "parked")]);
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://127.0.0.1:1".into(),
        identifier: "V1".into(),
        token: "t".into(),
        transmit_ms: 10_000,
        reconnect_initial_ms: 1_000,
        ..ServiceConfig::default()
    });
    let mut link = TestLink::new();
    link.online = false;
    svc.start(&mut bus).unwrap();
    svc.advance_to(0, &mut bus, &mut link);
    assert!(!svc.connected());
    svc.advance_to(10_000, &mut bus, &mut link);
    svc.advance_to(20_000, &mut bus, &mut link);
    assert!(link.sent.is_empty(), "offline snapshots must be discarded");

    bus.set(StateKey::Vehicle, &[("state", "ready")]);
    link.online = true;
    svc.advance_to(25_000, &mut bus, &mut link);
    link.inbound.push_back(v1_auth_response());
    svc.pump(&mut bus, &mut link);
    assert!(svc.connected());
    let binaries = link.binary_sent();
    let types: Vec<FrameType> = binaries
        .iter()
        .map(|bytes| crate::codec::decode_frame(bytes).unwrap().0.frame_type)
        .collect();
    assert_eq!(
        types,
        vec![FrameType::State],
        "reconnect must send one fresh state and no offline batch: {types:?}"
    );
    assert!(!link
        .text_sent()
        .iter()
        .any(|text| text.contains("telemetry_batch")));
    let (_, inner) = crate::codec::decode_frame(binaries[0]).unwrap();
    let state = crate::codec::decode_state(&inner).unwrap();
    assert!(state.hashes.iter().any(|hash| hash.name == "vehicle"
        && hash
            .fields
            .iter()
            .any(|field| field.key == "state" && field.value == "ready")));
}

#[test]
fn vehicle_state_change_is_an_ordinary_delta_not_a_full_snapshot() {
    use crate::codec::{self, FrameType};
    let mut bus = MemBus::new();
    bus.set(StateKey::Vehicle, &[("state", "parked")]);
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://127.0.0.1:1".into(),
        identifier: "V1".into(),
        token: "t".into(),
        ..ServiceConfig::default()
    });
    let mut link = TestLink::new();
    connect_service(&mut svc, &mut bus, &mut link);
    assert_eq!(link.binary_sent().len(), 1);

    bus.set(StateKey::Vehicle, &[("state", "stand-by")]);
    svc.flush(&mut bus, &mut link, false);
    let binaries = link.binary_sent();
    assert_eq!(binaries.len(), 2);
    let (env, inner) = codec::decode_frame(binaries[1]).unwrap();
    assert_eq!(env.frame_type, FrameType::Delta);
    let delta = codec::decode_delta(&inner).unwrap();
    assert!(delta.changes.iter().any(|hash| hash.name == "vehicle"
        && hash
            .fields
            .iter()
            .any(|field| field.key == "state" && field.value == "stand-by")));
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
        fn send(&mut self, _frame: Frame) -> Result<(), LinkError> {
            self.sends += 1;
            if self.sends == self.fail_on_send {
                return Err(LinkError::Io("connection reset".into()));
            }
            Ok(())
        }
        fn recv(&mut self) -> Result<Option<Frame>, LinkError> {
            Ok(if self.inbound.is_empty() {
                None
            } else {
                Some(text_frame(self.inbound.remove(0)))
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
        "scootie-telemetry-flush-err-{}-{nanos}",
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
    assert!(link.closes >= 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cold_offline_boot_discards_periodic_snapshots_and_sends_one_fresh_state() {
    let mut bus = MemBus::new();
    bus.set(StateKey::Vehicle, &[("state", "parked")]);
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://127.0.0.1:1".into(),
        identifier: "V1".into(),
        token: "t".into(),
        transmit_ms: 10_000,
        reconnect_initial_ms: 60_000,
        ..ServiceConfig::default()
    });
    let mut link = TestLink::new();
    link.online = false;
    svc.start(&mut bus).unwrap();
    svc.advance_to(0, &mut bus, &mut link);
    assert!(!svc.connected());
    svc.advance_to(10_000, &mut bus, &mut link);
    svc.advance_to(20_000, &mut bus, &mut link);
    assert!(link.sent.is_empty(), "nothing is sent while offline");
    assert!(
        !svc.journal().iter().any(|line| line.contains("batch-sent")),
        "offline snapshots must not be buffered"
    );

    link.online = true;
    let retry_at = svc.next_attempt_at;
    svc.advance_to(retry_at, &mut bus, &mut link);
    link.push_text(r#"{"type":"auth_response","status":"success"}"#);
    svc.pump(&mut bus, &mut link);
    assert!(svc.connected());
    let texts = link.text_sent();
    assert!(!texts.iter().any(|text| text.contains("telemetry_batch")));
    assert_eq!(
        texts
            .iter()
            .filter(|text| text.contains("\"type\":\"state\""))
            .count(),
        1,
        "reconnect sends exactly one fresh state snapshot: {texts:?}"
    );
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
        fn send(&mut self, _frame: Frame) -> Result<(), LinkError> {
            self.sends += 1;
            if self.fail_send {
                return Err(LinkError::Io("broken pipe".into()));
            }
            Ok(())
        }
        fn recv(&mut self) -> Result<Option<Frame>, LinkError> {
            Ok(if self.inbound.is_empty() {
                None
            } else {
                Some(text_frame(self.inbound.remove(0)))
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
        "scootie-telemetry-send-errs-{}-{nanos}",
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
fn v1_events_batch_resend_after_reconnect_and_prune_only_on_ack() {
    use crate::codec::{self, FrameType};
    let mut bus = MemBus::new();
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://127.0.0.1:1".into(),
        identifier: "V1".into(),
        token: "t".into(),
        ..ServiceConfig::default()
    });
    let mut link = TestLink::new();
    connect_service(&mut svc, &mut bus, &mut link);
    assert_eq!(link.binary_sent().len(), 1);

    let last_event_batch = |link: &TestLink| -> Vec<codec::Event> {
        let bytes = link
            .binary_sent()
            .into_iter()
            .rev()
            .find(|bytes| codec::decode_frame(bytes).unwrap().0.frame_type == FrameType::EventBatch)
            .expect("event batch frame");
        let (_, inner) = codec::decode_frame(bytes).unwrap();
        codec::decode_event_batch(&inner).unwrap().events
    };

    svc.topic_event("events:faults", b"+\t1\tengine");
    svc.pump(&mut bus, &mut link);
    let events = last_event_batch(&link);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].id, 1);
    assert_eq!(events[0].name, "fault");
    assert_eq!(
        events[0]
            .data
            .iter()
            .find(|field| field.key == "code")
            .map(|field| field.value.as_str()),
        Some("1")
    );
    assert_eq!(svc.event_buffer.len(), 1, "events stay queued until ACK");
    assert_eq!(svc.stats.events_sent, 1);

    // Next flush sends only the new event id, not a resend of the unacked one.
    svc.topic_event("events:faults", b"+\t2\tengine");
    svc.pump(&mut bus, &mut link);
    let events = last_event_batch(&link);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].id, 2);
    assert_eq!(svc.event_buffer.len(), 2);

    // ACK prunes only events at or below the acknowledged id.
    link.push_binary(codec::encode_frame(FrameType::Ack, 1, 0, &[]));
    svc.pump(&mut bus, &mut link);
    assert_eq!(
        svc.event_buffer.iter().map(|e| e.id).collect::<Vec<_>>(),
        vec![2]
    );
    link.push_binary(codec::encode_frame(FrameType::Ack, 2, 0, &[]));
    svc.pump(&mut bus, &mut link);
    assert!(svc.event_buffer.is_empty());

    // An unacknowledged event is resent after a reconnect.
    svc.topic_event("events:faults", b"+\t3\tengine");
    svc.pump(&mut bus, &mut link);
    assert_eq!(
        svc.event_buffer.iter().map(|e| e.id).collect::<Vec<_>>(),
        vec![3]
    );
    svc.on_disconnect(&mut bus, &mut link, "simulated drop");
    assert_eq!(svc.event_buffer.len(), 1);
    let retry_at = svc.next_attempt_at;
    svc.advance_to(retry_at, &mut bus, &mut link);
    link.push_text(
        r#"{"type":"auth_response","status":"success","protocol_version":1,"encoding":"binary"}"#,
    );
    svc.pump(&mut bus, &mut link);
    assert!(svc.connected());
    let events = last_event_batch(&link);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].id, 3);
}

#[test]
fn inbound_liveness_timeout_is_scheduled_and_reset_by_inbound_frames() {
    use crate::codec::{self, FrameType};
    let mut bus = MemBus::new();
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://127.0.0.1:1".into(),
        identifier: "V1".into(),
        token: "t".into(),
        ..ServiceConfig::default()
    });
    let mut link = TestLink::new();
    connect_service(&mut svc, &mut bus, &mut link);
    assert_eq!(svc.next_deadline(), Some(60_000));
    svc.advance_to(60_000, &mut bus, &mut link);
    assert!(svc.connected());
    assert!(svc.stable_reset_done);
    assert_eq!(
        svc.next_deadline(),
        Some(120_000),
        "liveness deadline must drive wake scheduling"
    );
    svc.advance_to(119_999, &mut bus, &mut link);
    assert!(svc.connected());
    svc.advance_to(120_000, &mut bus, &mut link);
    assert!(
        svc.connected(),
        "advance_to only wakes; pump checks liveness"
    );
    svc.pump(&mut bus, &mut link);
    assert!(
        !svc.connected(),
        "120 s without inbound traffic disconnects"
    );
    assert!(svc
        .journal()
        .iter()
        .any(|line| line.contains("liveness timeout")));

    // Reconnect; an inbound keepalive/activity resets the liveness deadline.
    let mut link = TestLink::new();
    let retry_at = svc.next_attempt_at;
    svc.advance_to(retry_at, &mut bus, &mut link);
    link.push_text(
        r#"{"type":"auth_response","status":"success","protocol_version":1,"encoding":"binary"}"#,
    );
    svc.pump(&mut bus, &mut link);
    assert!(svc.connected());
    let connected_at = retry_at;
    svc.advance_to(connected_at + 100_000, &mut bus, &mut link);
    assert!(svc.connected());
    let keepalive = codec::encode_frame(FrameType::Keepalive, 0, 0, &[]);
    link.push_binary(keepalive);
    svc.pump(&mut bus, &mut link);
    assert_eq!(svc.liveness_deadline, Some(connected_at + 220_000));
    svc.advance_to(connected_at + 219_999, &mut bus, &mut link);
    assert!(svc.connected());
    svc.advance_to(connected_at + 220_000, &mut bus, &mut link);
    svc.pump(&mut bus, &mut link);
    assert!(!svc.connected());
}

#[test]
fn v1_event_ids_are_unique_across_boots_and_monotonic_within_a_boot() {
    let mut first = Service::new(ServiceConfig::default());
    first.set_wall_ms(0);
    first.set_boot_nonce(0x1234);
    first.topic_event("events:faults", b"+\t1\tengine");
    let first_id = first.event_buffer[0].id;
    assert_eq!(first_id, (0x1234u64 << 32) | 1);

    first.topic_event("events:faults", b"-\t1\tengine");
    assert_eq!(first.event_buffer[1].id, first_id + 1);

    let mut rebooted = Service::new(ServiceConfig::default());
    rebooted.set_wall_ms(0);
    rebooted.set_boot_nonce(0x5678);
    rebooted.topic_event("events:faults", b"+\t2\tengine");
    assert_ne!(
        rebooted.event_buffer[0].id, first_id,
        "a reboot with an unset clock must not reuse ids already seen by the cloud"
    );
}

#[test]
fn v1_partial_ack_resends_gap_events_before_newer_events() {
    use crate::codec::{self, FrameType};
    let mut bus = MemBus::new();
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://127.0.0.1:1".into(),
        identifier: "V1".into(),
        token: "t".into(),
        ..ServiceConfig::default()
    });
    let mut link = TestLink::new();
    connect_service(&mut svc, &mut bus, &mut link);

    let batches = |link: &TestLink| -> Vec<Vec<codec::Event>> {
        link.binary_sent()
            .into_iter()
            .filter_map(|bytes| {
                let (env, inner) = codec::decode_frame(bytes).unwrap();
                if env.frame_type != FrameType::EventBatch {
                    return None;
                }
                Some(codec::decode_event_batch(&inner).unwrap().events)
            })
            .collect()
    };

    for i in 1..=3 {
        svc.topic_event("events:faults", format!("+\t{i}\tengine").as_bytes());
    }
    svc.pump(&mut bus, &mut link);
    assert_eq!(
        batches(&link)[0].iter().map(|e| e.id).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );

    // A partial ACK must make 2 and 3 eligible to resend, not skip them.
    link.push_binary(codec::encode_frame(FrameType::Ack, 1, 0, &[]));
    svc.pump(&mut bus, &mut link);
    let resent = batches(&link)
        .last()
        .unwrap()
        .iter()
        .map(|e| e.id)
        .collect::<Vec<_>>();
    assert_eq!(resent, vec![2, 3]);
}

#[test]
fn connectivity_regained_restarts_a_pending_connect_attempt() {
    let mut bus = MemBus::new();
    bus.set(StateKey::Internet, &[("status", "disconnected")]);
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://127.0.0.1:1".into(),
        identifier: "V1".into(),
        token: "t".into(),
        ..ServiceConfig::default()
    });
    let mut link = TestLink::new();
    link.defer_start = true;
    svc.start(&mut bus).unwrap();
    svc.advance_to(0, &mut bus, &mut link);
    assert_eq!(link.starts, 1);
    assert_eq!(svc.conn, Conn::Connecting);

    bus.set(StateKey::Internet, &[("status", "connected")]);
    svc.pump(&mut bus, &mut link);
    assert_eq!(
        link.starts, 2,
        "connectivity regained must restart an in-flight dial immediately"
    );
    assert_eq!(svc.conn, Conn::Connecting);
}

#[test]
fn inbound_activity_observed_during_recv_refreshes_liveness_before_timeout() {
    let mut bus = MemBus::new();
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://127.0.0.1:1".into(),
        identifier: "V1".into(),
        token: "t".into(),
        ..ServiceConfig::default()
    });
    let mut link = TestLink::new();
    connect_service(&mut svc, &mut bus, &mut link);
    svc.advance_to(119_999, &mut bus, &mut link);
    svc.advance_to(120_000, &mut bus, &mut link);
    link.activate_on_recv = true;
    svc.pump(&mut bus, &mut link);
    assert!(
        svc.connected(),
        "ping/pong activity consumed in recv must beat the timeout check"
    );
    assert_eq!(svc.liveness_deadline, Some(240_000));
}

#[test]
fn v1_event_backlog_is_chunked_into_bounded_batches() {
    use crate::codec::{self, FrameType};
    let mut bus = MemBus::new();
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://127.0.0.1:1".into(),
        identifier: "V1".into(),
        token: "t".into(),
        ..ServiceConfig::default()
    });
    let mut link = TestLink::new();
    connect_service(&mut svc, &mut bus, &mut link);

    for i in 0..150 {
        svc.topic_event("events:faults", format!("+\t{i}\tengine").as_bytes());
    }
    svc.pump(&mut bus, &mut link);

    let batches: Vec<Vec<codec::Event>> = link
        .binary_sent()
        .into_iter()
        .filter_map(|bytes| {
            let (env, inner) = codec::decode_frame(bytes).unwrap();
            if env.frame_type != FrameType::EventBatch {
                return None;
            }
            assert!(
                bytes.len() < 1024 * 1024,
                "batch frame must fit the server read limit"
            );
            Some(codec::decode_event_batch(&inner).unwrap().events)
        })
        .collect();
    assert!(batches.len() >= 3, "150 events must span multiple frames");
    assert!(batches.iter().all(|batch| batch.len() <= 64));
    assert_eq!(batches.iter().map(Vec::len).sum::<usize>(), 150);
    let highest = batches
        .iter()
        .flat_map(|batch| batch.iter().map(|event| event.id))
        .max()
        .unwrap();
    link.push_binary(codec::encode_frame(FrameType::Ack, highest, 0, &[]));
    svc.pump(&mut bus, &mut link);
    assert!(svc.event_buffer.is_empty());
}

#[test]
fn reconnect_jitter_is_deterministic_and_bounded_within_25_percent() {
    for base in [1_000u64, 2_000, 8_000, 60_000] {
        for attempt in 0..32u32 {
            let first = jittered_delay(base, attempt);
            let second = jittered_delay(base, attempt);
            assert_eq!(first, second, "jitter must be deterministic");
            assert_eq!(first, jittered_delay(base, attempt));
            let low = base - base / 4;
            let high = base + base / 4;
            assert!(
                (low..=high).contains(&first),
                "delay {first} outside [{low}, {high}] for base {base} attempt {attempt}"
            );
        }
    }
}

#[test]
fn backoff_caps_at_60s_and_resets_only_after_60s_stable_connection() {
    let mut bus = MemBus::new();
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://127.0.0.1:1".into(),
        identifier: "V1".into(),
        token: "t".into(),
        reconnect_initial_ms: 1_000,
        ..ServiceConfig::default()
    });
    let mut link = TestLink::new();
    link.online = false;
    svc.start(&mut bus).unwrap();
    let mut now = 0u64;
    let mut base = 1_000u64;
    for _ in 0..8 {
        svc.advance_to(now, &mut bus, &mut link);
        let delay = svc.next_attempt_at - now;
        assert!(
            (base - base / 4..=base + base / 4).contains(&delay),
            "delay {delay} out of jitter bounds for base {base}"
        );
        assert_eq!(svc.retry_ms, (base * 2).min(60_000));
        now = svc.next_attempt_at;
        base = svc.retry_ms;
    }
    assert_eq!(svc.retry_ms, 60_000, "backoff cap is 60 s");

    // One capped attempt keeps the jittered delay inside +/-25% of 60 s.
    svc.advance_to(now, &mut bus, &mut link);
    let delay = svc.next_attempt_at - now;
    assert!((45_000..=75_000).contains(&delay), "{delay}");
    assert_eq!(svc.retry_ms, 60_000);

    // Successful auth does not reset backoff until the connection is stable.
    link.online = true;
    let auth_at = svc.next_attempt_at;
    svc.advance_to(auth_at, &mut bus, &mut link);
    link.inbound.push_back(v0_auth_response());
    svc.pump(&mut bus, &mut link);
    assert!(svc.connected());
    assert_eq!(svc.retry_ms, 60_000, "auth success must not reset backoff");

    svc.advance_to(auth_at + 30_000, &mut bus, &mut link);
    assert!(svc.connected());
    svc.on_disconnect(&mut bus, &mut link, "drop before stable");
    let drop_at = auth_at + 30_000;
    let delay = svc.next_attempt_at - drop_at;
    assert!((45_000..=75_000).contains(&delay), "{delay}");
    assert_eq!(
        svc.retry_ms, 60_000,
        "short connection must not reset backoff"
    );

    // Reconnect and stay stable for 60 s: backoff resets to the initial delay.
    let retry_at = svc.next_attempt_at;
    svc.advance_to(retry_at, &mut bus, &mut link);
    link.inbound.push_back(v0_auth_response());
    svc.pump(&mut bus, &mut link);
    assert!(svc.connected());
    svc.advance_to(retry_at + 59_999, &mut bus, &mut link);
    assert_eq!(svc.retry_ms, 60_000);
    svc.advance_to(retry_at + 60_000, &mut bus, &mut link);
    assert_eq!(svc.retry_ms, 1_000);
    assert!(svc.stable_reset_done);
}

#[test]
fn connectivity_regained_triggers_an_immediate_retry_while_disconnected() {
    let mut bus = MemBus::new();
    bus.set(StateKey::Internet, &[("status", "disconnected")]);
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://127.0.0.1:1".into(),
        identifier: "V1".into(),
        token: "t".into(),
        reconnect_initial_ms: 60_000,
        ..ServiceConfig::default()
    });
    let mut link = TestLink::new();
    link.online = false;
    svc.start(&mut bus).unwrap();
    svc.advance_to(0, &mut bus, &mut link);
    assert!(!svc.connected());
    assert!(svc.next_attempt_at > 0);

    link.online = true;
    bus.set(StateKey::Internet, &[("status", "connected")]);
    let connects_before = link.connects;
    svc.pump(&mut bus, &mut link);
    assert_eq!(
        link.connects,
        connects_before + 1,
        "connectivity transition must retry immediately"
    );
    assert_eq!(svc.next_attempt_at, 0);
    assert!(link
        .text_sent()
        .last()
        .is_some_and(|frame| frame.contains("\"type\":\"auth\"")));
}

#[test]
fn same_endpoint_reconfigure_is_a_noop() {
    let mut bus = MemBus::new();
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://old.example/ws".into(),
        identifier: "OLD".into(),
        token: "old-token".into(),
        ..ServiceConfig::default()
    });
    let mut link = TestLink::new();
    connect_service(&mut svc, &mut bus, &mut link);
    let closes = link.closes;
    svc.reconfigure(svc.cfg.clone(), &mut bus, &mut link);
    assert_eq!(link.closes, closes, "unchanged endpoint must not close");
    assert!(svc.connected(), "unchanged endpoint must not disconnect");
}

#[test]
fn reconfigure_changes_endpoint_closes_resets_and_dials_immediately() {
    let mut bus = MemBus::new();
    bus.set(StateKey::Vehicle, &[("state", "parked")]);
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://old.example/ws".into(),
        identifier: "OLD".into(),
        token: "old-token".into(),
        reconnect_initial_ms: 1_000,
        ..ServiceConfig::default()
    });
    let mut link = TestLink::new();
    connect_service(&mut svc, &mut bus, &mut link);
    assert_eq!(link.started_urls, vec!["ws://old.example/ws"]);

    svc.topic_event("events:faults", b"+\t1\tengine");
    svc.pump(&mut bus, &mut link);
    assert_eq!(svc.event_sent_up_to, 1);
    assert!(svc.sent_flat.is_some());
    svc.retry_ms = 30_000;
    svc.backoff_attempt = 4;
    svc.pending = Some((Priority::Quick, 99_999));
    let closes = link.closes;

    svc.reconfigure(
        ServiceConfig {
            server_url: "ws://new.example/ws".into(),
            identifier: "NEW".into(),
            token: "new-token".into(),
            reconnect_initial_ms: 1_000,
            ..ServiceConfig::default()
        },
        &mut bus,
        &mut link,
    );
    assert_eq!(link.closes, closes + 1, "old link must be closed");
    assert!(!svc.connected());
    assert_eq!(svc.conn, Conn::Disconnected);
    assert_eq!(svc.next_attempt_at, svc.now, "reconnect must be immediate");
    assert_eq!(svc.retry_ms, 1_000, "backoff resets to initial");
    assert_eq!(svc.backoff_attempt, 0);
    assert!(svc.sent_flat.is_none(), "fresh snapshot baseline required");
    assert_eq!(svc.event_sent_up_to, 0, "unacked events must resend");
    assert!(svc.pending.is_none());
    assert_eq!(svc.event_buffer.len(), 1, "event buffer is preserved");
    assert_eq!(svc.protocol_version, 1, "protocol preference is preserved");
    assert_eq!(svc.cfg.server_url, "ws://new.example/ws");
    let remote =
        <MemBus as scootie_bus::StateBus>::state_get(&mut bus, StateKey::RemoteAccess).unwrap();
    assert_eq!(
        remote
            .get(bus::F_UPLINK)
            .map(ToString::to_string)
            .as_deref(),
        Some("disconnected")
    );
    let internet =
        <MemBus as scootie_bus::StateBus>::state_get(&mut bus, StateKey::Internet).unwrap();
    assert_eq!(
        internet
            .get(bus::F_UNU_CLOUD)
            .map(ToString::to_string)
            .as_deref(),
        Some("disconnected")
    );

    let binaries_before = link.binary_sent().len();
    svc.advance_to(svc.now, &mut bus, &mut link);
    assert_eq!(link.starts, 2);
    assert_eq!(link.started_urls.last().unwrap(), "ws://new.example/ws");
    let auth = link
        .text_sent()
        .iter()
        .rev()
        .find(|frame| frame.contains("\"type\":\"auth\""))
        .copied()
        .unwrap();
    assert!(auth.contains("NEW") && auth.contains("new-token"), "{auth}");

    link.push_text(
        r#"{"type":"auth_response","status":"success","protocol_version":1,"encoding":"binary"}"#,
    );
    svc.pump(&mut bus, &mut link);
    assert!(svc.connected());
    let binaries = link.binary_sent();
    assert!(
        binaries.len() >= binaries_before + 2,
        "new connection must send a fresh state snapshot and resend the unacked event"
    );
    let frames: Vec<_> = binaries[binaries_before..]
        .iter()
        .map(|bytes| crate::codec::decode_frame(bytes).unwrap().0.frame_type)
        .collect();
    assert!(
        frames.contains(&crate::codec::FrameType::State),
        "{frames:?}"
    );
    assert!(
        frames.contains(&crate::codec::FrameType::EventBatch),
        "{frames:?}"
    );
    assert_eq!(svc.event_sent_up_to, 1);
}

#[test]
fn disabling_closes_and_prevents_all_dials() {
    let mut bus = MemBus::new();
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://old.example/ws".into(),
        identifier: "OLD".into(),
        token: "old-token".into(),
        reconnect_initial_ms: 100,
        ..ServiceConfig::default()
    });
    let mut link = TestLink::new();
    connect_service(&mut svc, &mut bus, &mut link);
    let closes = link.closes;
    let starts = link.starts;
    let sent_before = link.sent.len();

    svc.reconfigure(
        ServiceConfig {
            enabled: false,
            server_url: "ws://old.example/ws".into(),
            identifier: "OLD".into(),
            token: "old-token".into(),
            ..ServiceConfig::default()
        },
        &mut bus,
        &mut link,
    );
    assert_eq!(link.closes, closes + 1);
    assert!(!svc.connected());
    assert_eq!(svc.conn, Conn::Disconnected);
    assert_eq!(
        svc.next_deadline(),
        None,
        "disabled service has no dial timer"
    );
    let remote =
        <MemBus as scootie_bus::StateBus>::state_get(&mut bus, StateKey::RemoteAccess).unwrap();
    assert_eq!(
        remote
            .get(bus::F_UPLINK)
            .map(ToString::to_string)
            .as_deref(),
        Some("disconnected")
    );

    for now in [1_000, 60_000, 3_600_000] {
        svc.advance_to(now, &mut bus, &mut link);
        assert_eq!(link.starts, starts, "disabled service must never dial");
        assert_eq!(
            link.sent.len(),
            sent_before,
            "disabled service sends nothing"
        );
        assert!(!svc.connected());
    }
    // Reconfigure while disabled still does not dial.
    svc.reconfigure(
        ServiceConfig {
            enabled: false,
            server_url: "ws://other.example/ws".into(),
            identifier: "OTHER".into(),
            token: "other-token".into(),
            ..ServiceConfig::default()
        },
        &mut bus,
        &mut link,
    );
    svc.advance_to(3_700_000, &mut bus, &mut link);
    assert_eq!(link.starts, starts);
}

#[test]
fn re_enabling_dials_immediately() {
    let mut bus = MemBus::new();
    let mut svc = Service::new(ServiceConfig {
        enabled: false,
        server_url: "ws://old.example/ws".into(),
        identifier: "OLD".into(),
        token: "old-token".into(),
        ..ServiceConfig::default()
    });
    let mut link = TestLink::new();
    svc.start(&mut bus).unwrap();
    svc.advance_to(0, &mut bus, &mut link);
    assert_eq!(link.starts, 0, "disabled start must stay idle");

    svc.reconfigure(
        ServiceConfig {
            enabled: true,
            server_url: "ws://new.example/ws".into(),
            identifier: "NEW".into(),
            token: "new-token".into(),
            ..ServiceConfig::default()
        },
        &mut bus,
        &mut link,
    );
    assert_eq!(svc.next_attempt_at, svc.now);
    svc.advance_to(svc.now, &mut bus, &mut link);
    assert_eq!(link.starts, 1);
    assert_eq!(link.started_urls, vec!["ws://new.example/ws"]);
    let auth = link
        .text_sent()
        .iter()
        .find(|frame| frame.contains("\"type\":\"auth\""))
        .copied()
        .unwrap();
    assert!(auth.contains("NEW") && auth.contains("new-token"), "{auth}");
    link.push_text(r#"{"type":"auth_response","status":"success"}"#);
    svc.pump(&mut bus, &mut link);
    assert!(svc.connected());
}

#[test]
fn incomplete_or_disabled_config_stays_idle_and_never_dials() {
    let configs = [
        ServiceConfig::default(),
        ServiceConfig {
            server_url: "ws://incomplete.example/ws".into(),
            identifier: "ID".into(),
            ..ServiceConfig::default()
        },
        ServiceConfig {
            server_url: "ws://incomplete.example/ws".into(),
            token: "token".into(),
            ..ServiceConfig::default()
        },
        ServiceConfig {
            enabled: false,
            server_url: "ws://disabled.example/ws".into(),
            identifier: "ID".into(),
            token: "token".into(),
            ..ServiceConfig::default()
        },
    ];
    for cfg in configs {
        let mut bus = MemBus::new();
        let mut svc = Service::new(cfg);
        let mut link = TestLink::new();
        svc.start(&mut bus).unwrap();
        svc.advance_to(0, &mut bus, &mut link);
        svc.try_connect(&mut link);
        svc.advance_to(60_000, &mut bus, &mut link);
        assert_eq!(link.starts, 0, "incomplete config must not dial");
        assert_eq!(link.connects, 0);
        assert!(!svc.connected());
        assert_eq!(svc.next_deadline(), None);
    }
}

#[test]
fn cloud_telemetry_never_exports_cloud_settings_or_token() {
    let mut bus = MemBus::new();
    bus.set(
        StateKey::Settings,
        &[
            ("cloud.enabled", "true"),
            ("cloud.identifier", "VEHICLE-1"),
            ("cloud.server-url", "wss://user:pass@uplink.example/ws"),
            ("cloud.token", "super-secret-token"),
            ("updates.mdb.channel", "stable"),
        ],
    );
    bus.set(StateKey::Vehicle, &[("state", "parked")]);
    let mut svc = Service::new(ServiceConfig {
        server_url: "wss://user:pass@uplink.example/ws".into(),
        identifier: "VEHICLE-1".into(),
        token: "super-secret-token".into(),
        ..ServiceConfig::default()
    });
    let collected = svc.collect(&mut bus);
    let text = collected.to_string();
    assert!(
        !text.contains("cloud."),
        "cloud settings must not be exported: {text}"
    );
    assert!(
        !text.contains("super-secret-token"),
        "cloud token must never appear in telemetry state: {text}"
    );
    assert!(
        !text.contains("user:pass"),
        "endpoint credentials must not appear in telemetry state: {text}"
    );
    let settings = collected.get("settings").unwrap();
    assert_eq!(
        settings.get("updates.mdb.channel").and_then(Json::as_str),
        Some("stable")
    );
    assert!(settings.get("cloud.enabled").is_none());
    assert!(settings.get("cloud.token").is_none());
}

#[test]
fn alarm_enable_and_disable_write_the_alarm_setting() {
    let mut bus = MemBus::new();
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://127.0.0.1:1".into(),
        identifier: "V1".into(),
        token: "t".into(),
        ..ServiceConfig::default()
    });
    let mut link = TestLink::new();
    svc.start(&mut bus).unwrap();
    svc.advance_to(0, &mut bus, &mut link);
    link.inbound.push_back(v0_auth_response());
    svc.pump(&mut bus, &mut link);
    assert!(svc.connected());

    link.push_text(r#"{"type":"command","request_id":"alarm-on","command":"alarm_enable"}"#);
    svc.pump(&mut bus, &mut link);
    let settings =
        <MemBus as scootie_bus::StateBus>::state_get(&mut bus, StateKey::Settings).unwrap();
    assert_eq!(
        settings.get("alarm.enabled"),
        Some(&Val::Text("true".into()))
    );
    assert!(link
        .text_sent()
        .iter()
        .any(|frame| frame.contains("\"request_id\":\"alarm-on\"")
            && frame.contains("\"status\":\"success\"")));

    link.push_text(r#"{"type":"command","request_id":"alarm-off","command":"alarm_disable"}"#);
    svc.pump(&mut bus, &mut link);
    let settings =
        <MemBus as scootie_bus::StateBus>::state_get(&mut bus, StateKey::Settings).unwrap();
    assert_eq!(
        settings.get("alarm.enabled"),
        Some(&Val::Text("false".into()))
    );
    assert!(link
        .text_sent()
        .iter()
        .any(|frame| frame.contains("\"request_id\":\"alarm-off\"")
            && frame.contains("\"status\":\"success\"")));
}

fn connect_v0(svc: &mut Service, bus: &mut MemBus, link: &mut TestLink) {
    svc.start(bus).unwrap();
    svc.advance_to(0, bus, link);
    link.push_text(r#"{"type":"auth_response","status":"success"}"#);
    svc.pump(bus, link);
    assert!(svc.connected());
    bus.pushes.clear();
    bus.rpc_calls.clear();
    bus.queued.clear();
}

fn text_command(
    svc: &mut Service,
    bus: &mut MemBus,
    link: &mut TestLink,
    request_id: &str,
    command: &str,
    params: Json,
) -> Json {
    let frame = Json::obj()
        .set("type", Json::str("command"))
        .set("request_id", Json::str(request_id))
        .set("command", Json::str(command))
        .set("params", params)
        .to_string();
    link.push_text(frame);
    svc.pump(bus, link);
    let needle = format!("\"request_id\":\"{request_id}\"");
    let text = link
        .text_sent()
        .into_iter()
        .rev()
        .find(|frame| frame.contains("\"type\":\"command_response\"") && frame.contains(&needle))
        .unwrap_or_else(|| panic!("missing response for {request_id}"));
    crate::json::parse(text).expect("valid command_response json")
}

fn new_connected_v0() -> (MemBus, Service, TestLink) {
    let mut bus = MemBus::new();
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://127.0.0.1:1".into(),
        identifier: "V1".into(),
        token: "t".into(),
        ..ServiceConfig::default()
    });
    let mut link = TestLink::new();
    connect_v0(&mut svc, &mut bus, &mut link);
    (bus, svc, link)
}

#[test]
fn setting_set_uses_firmware_allowlist_and_rejects_cloud_and_keycard_keys() {
    let (mut bus, mut svc, mut link) = new_connected_v0();
    let resp = text_command(
        &mut svc,
        &mut bus,
        &mut link,
        "set-1",
        "setting_set",
        Json::obj()
            .set("key", Json::str("alarm.honk"))
            .set("value", Json::str("true")),
    );
    assert_eq!(resp.get("status").and_then(Json::as_str), Some("success"));
    let settings =
        <MemBus as scootie_bus::StateBus>::state_get(&mut bus, StateKey::Settings).unwrap();
    assert_eq!(settings.get("alarm.honk"), Some(&Val::Text("true".into())));
    assert_eq!(bus.pushes.len(), 1);
    assert_eq!(bus.pushes[0].0, StateKey::Settings);
    assert_eq!(bus.pushes[0].1.len(), 1);

    // Cloud provisioning and keycard credentials are never cloud-writable.
    bus.pushes.clear();
    for (id, key, value) in [
        ("cloud-1", "cloud.enabled", "true"),
        ("cloud-2", "cloud.identifier", "V2"),
        ("cloud-3", "cloud.server-url", "wss://evil.example/ws"),
        ("cloud-4", "cloud.token", "stolen"),
        ("keycard-1", "keycard.authorized", "04A1"),
        ("keycard-2", "keycard.masters", "NONE"),
        ("unknown-1", "alarm.unknown", "x"),
    ] {
        let resp = text_command(
            &mut svc,
            &mut bus,
            &mut link,
            id,
            "setting_set",
            Json::obj()
                .set("key", Json::str(key))
                .set("value", Json::str(value)),
        );
        assert_eq!(
            resp.get("status").and_then(Json::as_str),
            Some("failed"),
            "{key} must be rejected: {resp}"
        );
        assert!(!resp
            .get("error")
            .and_then(Json::as_str)
            .unwrap_or("")
            .is_empty());
    }
    assert!(bus.pushes.is_empty(), "rejected keys must not be pushed");
    let settings =
        <MemBus as scootie_bus::StateBus>::state_get(&mut bus, StateKey::Settings).unwrap();
    assert!(!settings.contains_key("cloud.enabled"));
    assert!(!settings.contains_key("keycard.authorized"));

    let malformed = text_command(
        &mut svc,
        &mut bus,
        &mut link,
        "bad-1",
        "setting_set",
        Json::obj().set("key", Json::str("alarm.honk")),
    );
    assert_eq!(
        malformed.get("status").and_then(Json::as_str),
        Some("failed")
    );
}

#[test]
fn sleep_schedule_set_validates_cron_and_pushes_three_fields_atomically() {
    let (mut bus, mut svc, mut link) = new_connected_v0();
    let resp = text_command(
        &mut svc,
        &mut bus,
        &mut link,
        "sleep-1",
        "sleep_schedule_set",
        Json::obj()
            .set("enabled", Json::Bool(true))
            .set("cron", Json::str("30 22 * * 1,5"))
            .set("duration", Json::str("1h")),
    );
    assert_eq!(
        resp.get("status").and_then(Json::as_str),
        Some("success"),
        "{resp}"
    );
    assert_eq!(bus.pushes.len(), 1, "all schedule fields in one push");
    assert_eq!(bus.pushes[0].0, StateKey::Settings);
    let pushed = &bus.pushes[0].1;
    assert_eq!(pushed.len(), 3);
    let settings =
        <MemBus as scootie_bus::StateBus>::state_get(&mut bus, StateKey::Settings).unwrap();
    assert_eq!(
        settings.get("pm.scheduled-hibernate-enabled"),
        Some(&Val::Text("true".into()))
    );
    assert_eq!(
        settings.get("pm.scheduled-hibernate-cron"),
        Some(&Val::Text("30 22 * * 1,5".into()))
    );
    assert_eq!(
        settings.get("pm.scheduled-hibernate-duration"),
        Some(&Val::Text("1h".into()))
    );

    // "0s" is an allowed duration string (the broker validates durations).
    bus.pushes.clear();
    let zero = text_command(
        &mut svc,
        &mut bus,
        &mut link,
        "sleep-2",
        "sleep_schedule_set",
        Json::obj()
            .set("enabled", Json::Bool(false))
            .set("cron", Json::str("0 0 * * *"))
            .set("duration", Json::str("0s")),
    );
    assert_eq!(
        zero.get("status").and_then(Json::as_str),
        Some("success"),
        "{zero}"
    );
    assert_eq!(bus.pushes.len(), 1);

    bus.pushes.clear();
    for (id, enabled, cron, duration) in [
        ("sleep-bad-1", Json::Bool(true), "60 22 * * *", "1h"),
        ("sleep-bad-2", Json::Bool(true), "0 24 * * *", "1h"),
        ("sleep-bad-3", Json::Bool(true), "0 22 1 * *", "1h"),
        ("sleep-bad-4", Json::Bool(true), "0 22 * * 7", "1h"),
        ("sleep-bad-5", Json::Bool(true), "0 22 * *", "1h"),
        (
            "sleep-bad-6",
            Json::String("yes".into()),
            "0 22 * * *",
            "1h",
        ),
        ("sleep-bad-7", Json::Bool(true), "0 22 * * *", ""),
    ] {
        let resp = text_command(
            &mut svc,
            &mut bus,
            &mut link,
            id,
            "sleep_schedule_set",
            Json::obj()
                .set("enabled", enabled)
                .set("cron", Json::str(cron))
                .set("duration", Json::str(duration)),
        );
        assert_eq!(
            resp.get("status").and_then(Json::as_str),
            Some("failed"),
            "{id} must fail: {resp}"
        );
    }
    assert!(
        bus.pushes.is_empty(),
        "invalid schedules must not be pushed"
    );
}

#[test]
fn navigation_destination_and_saved_place_commands_call_bus_rpcs() {
    let (mut bus, mut svc, mut link) = new_connected_v0();
    let resp = text_command(
        &mut svc,
        &mut bus,
        &mut link,
        "dest-1",
        "set_destination",
        Json::obj()
            .set("lat", Json::from(52.52))
            .set("lon", Json::from(13.405))
            .set("label", Json::str("Home")),
    );
    assert_eq!(
        resp.get("status").and_then(Json::as_str),
        Some("success"),
        "{resp}"
    );
    assert_eq!(bus.rpc_calls.len(), 1);
    let (method, payload, deadline) = &bus.rpc_calls[0];
    assert_eq!(method, "navigation.destination.set");
    assert_eq!(*deadline, 3_000);
    let body = crate::json::parse(std::str::from_utf8(payload).unwrap()).unwrap();
    assert_eq!(body.get("lat").and_then(Json::as_f64), Some(52.52));
    assert_eq!(body.get("lon").and_then(Json::as_f64), Some(13.405));
    assert_eq!(body.get("label").and_then(Json::as_str), Some("Home"));

    bus.rpc_calls.clear();
    let clear = text_command(
        &mut svc,
        &mut bus,
        &mut link,
        "dest-2",
        "clear_destination",
        Json::obj(),
    );
    assert_eq!(
        clear.get("status").and_then(Json::as_str),
        Some("success"),
        "{clear}"
    );
    assert_eq!(bus.rpc_calls[0].0, "navigation.destination.clear");
    assert_eq!(std::str::from_utf8(&bus.rpc_calls[0].1).unwrap(), "{}");

    bus.rpc_calls.clear();
    let too_long = "x".repeat(101);
    for (id, lat, lon, label) in [
        (
            "dest-bad-1",
            Json::from(91.0),
            Json::from(0.0),
            Json::str("x"),
        ),
        (
            "dest-bad-2",
            Json::from(0.0),
            Json::from(181.0),
            Json::str("x"),
        ),
        (
            "dest-bad-3",
            Json::from(0.0),
            Json::from(0.0),
            Json::str(too_long),
        ),
        (
            "dest-bad-4",
            Json::str("1"),
            Json::from(0.0),
            Json::str("x"),
        ),
    ] {
        let resp = text_command(
            &mut svc,
            &mut bus,
            &mut link,
            id,
            "set_destination",
            Json::obj()
                .set("lat", lat)
                .set("lon", lon)
                .set("label", label),
        );
        assert_eq!(
            resp.get("status").and_then(Json::as_str),
            Some("failed"),
            "{id}: {resp}"
        );
    }
    assert!(bus.rpc_calls.is_empty());

    let save = text_command(
        &mut svc,
        &mut bus,
        &mut link,
        "save-1",
        "save_place",
        Json::obj()
            .set("lat", Json::from(52.5))
            .set("lon", Json::from(13.4))
            .set("label", Json::str("Work")),
    );
    assert_eq!(
        save.get("status").and_then(Json::as_str),
        Some("success"),
        "{save}"
    );
    assert_eq!(bus.rpc_calls.len(), 1);
    assert_eq!(bus.rpc_calls[0].0, "settings:destinations.destination.save");
    let body = crate::json::parse(std::str::from_utf8(&bus.rpc_calls[0].1).unwrap()).unwrap();
    assert_eq!(body.get("latitude").and_then(Json::as_f64), Some(52.5));
    assert_eq!(body.get("longitude").and_then(Json::as_f64), Some(13.4));
    assert_eq!(body.get("label").and_then(Json::as_str), Some("Work"));

    bus.rpc_calls.clear();
    let too_long = "y".repeat(81);
    let bad_save = text_command(
        &mut svc,
        &mut bus,
        &mut link,
        "save-bad",
        "save_place",
        Json::obj()
            .set("lat", Json::from(52.5))
            .set("lon", Json::from(13.4))
            .set("label", Json::str(too_long)),
    );
    assert_eq!(
        bad_save.get("status").and_then(Json::as_str),
        Some("failed")
    );
    assert!(bus.rpc_calls.is_empty());

    bus.set(
        StateKey::Settings,
        &[
            (
                "dashboard.saved-locations.2.uuid",
                "ABCDEF00-0000-4000-8000-000000000001",
            ),
            ("dashboard.saved-locations.2.label", "Cafe"),
        ],
    );
    let delete = text_command(
        &mut svc,
        &mut bus,
        &mut link,
        "del-1",
        "delete_place",
        Json::obj().set("id", Json::str("abcdef00-0000-4000-8000-000000000001")),
    );
    assert_eq!(
        delete.get("status").and_then(Json::as_str),
        Some("success"),
        "{delete}"
    );
    assert_eq!(bus.rpc_calls.len(), 1);
    assert_eq!(
        bus.rpc_calls[0].0,
        "settings:destinations.destination.delete"
    );
    let body = crate::json::parse(std::str::from_utf8(&bus.rpc_calls[0].1).unwrap()).unwrap();
    assert_eq!(body.get("id").and_then(Json::as_u64), Some(2));

    bus.rpc_calls.clear();
    let missing = text_command(
        &mut svc,
        &mut bus,
        &mut link,
        "del-2",
        "delete_place",
        Json::obj().set("id", Json::str("00000000-0000-4000-8000-000000000000")),
    );
    assert_eq!(missing.get("status").and_then(Json::as_str), Some("failed"));
    assert_eq!(
        missing.get("error").and_then(Json::as_str),
        Some("location not found")
    );
    assert!(bus.rpc_calls.is_empty());
}

#[test]
fn guest_pass_commands_validate_and_return_rpc_data() {
    let (mut bus, mut svc, mut link) = new_connected_v0();
    let rpc_reply = r#"{"grant":{"id":"0102030405060708","label":"Guest","scope":2,"created_at":100,"expires_at":160,"revoked":false},"code":"scootie-access:1:abc:def:160:xyz"}"#;
    bus.rpc_result = Ok(rpc_reply.as_bytes().to_vec());
    let created = text_command(
        &mut svc,
        &mut bus,
        &mut link,
        "guest-1",
        "create_guest_pass",
        Json::obj()
            .set("label", Json::str("Guest"))
            .set("scope", Json::from(2))
            .set("ttl_s", Json::from(60)),
    );
    assert_eq!(
        created.get("status").and_then(Json::as_str),
        Some("success"),
        "{created}"
    );
    let expected = crate::json::parse(rpc_reply).unwrap();
    assert_eq!(created.get("data"), Some(&expected));
    assert_eq!(bus.rpc_calls.len(), 1);
    assert_eq!(bus.rpc_calls[0].0, "cloud.guest_pass.create");
    let body = crate::json::parse(std::str::from_utf8(&bus.rpc_calls[0].1).unwrap()).unwrap();
    assert_eq!(body.get("scope").and_then(Json::as_u64), Some(2));
    assert_eq!(body.get("ttl_s").and_then(Json::as_u64), Some(60));
    assert_eq!(body.get("label").and_then(Json::as_str), Some("Guest"));

    // Missing/blank label defaults to "Guest Pass".
    bus.rpc_calls.clear();
    let default_label = text_command(
        &mut svc,
        &mut bus,
        &mut link,
        "guest-2",
        "create_guest_pass",
        Json::obj()
            .set("scope", Json::from(4))
            .set("ttl_s", Json::from(2_592_000)),
    );
    assert_eq!(
        default_label.get("status").and_then(Json::as_str),
        Some("success")
    );
    let body = crate::json::parse(std::str::from_utf8(&bus.rpc_calls[0].1).unwrap()).unwrap();
    assert_eq!(body.get("label").and_then(Json::as_str), Some("Guest Pass"));

    bus.rpc_calls.clear();
    let too_long = "z".repeat(81);
    for (id, label, scope, ttl) in [
        ("guest-bad-1", "Guest", 0u64, 60u64),
        ("guest-bad-2", "Guest", 1, 60),
        ("guest-bad-3", "Guest", 8, 60),
        ("guest-bad-4", "Guest", 2, 59),
        ("guest-bad-5", "Guest", 2, 2_592_001),
    ] {
        let resp = text_command(
            &mut svc,
            &mut bus,
            &mut link,
            id,
            "create_guest_pass",
            Json::obj()
                .set("label", Json::str(label))
                .set("scope", Json::from(scope))
                .set("ttl_s", Json::from(ttl)),
        );
        assert_eq!(
            resp.get("status").and_then(Json::as_str),
            Some("failed"),
            "{id}: {resp}"
        );
    }
    let too_long_resp = text_command(
        &mut svc,
        &mut bus,
        &mut link,
        "guest-bad-6",
        "create_guest_pass",
        Json::obj()
            .set("label", Json::str(too_long))
            .set("scope", Json::from(2))
            .set("ttl_s", Json::from(60)),
    );
    assert_eq!(
        too_long_resp.get("status").and_then(Json::as_str),
        Some("failed")
    );
    assert!(bus.rpc_calls.is_empty());

    // RPC failure propagates as a failed command.
    bus.rpc_result = Err(scootie_bus::BusError::Broker("no handler".into()));
    let failed = text_command(
        &mut svc,
        &mut bus,
        &mut link,
        "guest-rpc-fail",
        "create_guest_pass",
        Json::obj()
            .set("label", Json::str("Guest"))
            .set("scope", Json::from(2))
            .set("ttl_s", Json::from(60)),
    );
    assert_eq!(failed.get("status").and_then(Json::as_str), Some("failed"));
    assert_eq!(
        failed.get("error").and_then(Json::as_str),
        Some("no handler")
    );

    bus.rpc_result = Ok(b"{}".to_vec());
    bus.rpc_calls.clear();
    let revoked = text_command(
        &mut svc,
        &mut bus,
        &mut link,
        "revoke-1",
        "revoke_guest_pass",
        Json::obj().set("id", Json::str("ABCDEF0123456789")),
    );
    assert_eq!(
        revoked.get("status").and_then(Json::as_str),
        Some("success"),
        "{revoked}"
    );
    assert_eq!(bus.rpc_calls[0].0, "cloud.guest_pass.revoke");
    let body = crate::json::parse(std::str::from_utf8(&bus.rpc_calls[0].1).unwrap()).unwrap();
    assert_eq!(
        body.get("id").and_then(Json::as_str),
        Some("abcdef0123456789")
    );

    bus.rpc_calls.clear();
    for (id, bad_id) in [
        ("revoke-bad-1", "abc"),
        ("revoke-bad-2", "gggggggggggggggg"),
        ("revoke-bad-3", "abcdef01234567890"),
    ] {
        let resp = text_command(
            &mut svc,
            &mut bus,
            &mut link,
            id,
            "revoke_guest_pass",
            Json::obj().set("id", Json::str(bad_id)),
        );
        assert_eq!(
            resp.get("status").and_then(Json::as_str),
            Some("failed"),
            "{id}"
        );
    }
    assert!(bus.rpc_calls.is_empty());
}

#[test]
fn guest_pass_binary_response_carries_data_json() {
    use crate::codec::FrameType;
    let mut bus = MemBus::new();
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://127.0.0.1:1".into(),
        identifier: "V1".into(),
        token: "t".into(),
        ..ServiceConfig::default()
    });
    let mut link = TestLink::new();
    connect_service(&mut svc, &mut bus, &mut link);
    let rpc_reply = br#"{"grant":{"id":"0102030405060708","label":"Guest","scope":2,"created_at":100,"expires_at":160,"revoked":false},"code":"scootie-access:1:abc:def:160:xyz"}"#;
    bus.rpc_result = Ok(rpc_reply.to_vec());
    let command = codec::Command {
        request_id: "bin-1".into(),
        command: "create_guest_pass".into(),
        params_json: br#"{"label":"Guest","scope":2,"ttl_s":60}"#.to_vec(),
    };
    let frame = codec::encode_frame(FrameType::Command, 0, 1, &codec::encode_command(&command));
    link.push_binary(frame);
    svc.pump(&mut bus, &mut link);
    let bytes = link
        .binary_sent()
        .into_iter()
        .rev()
        .find(|bytes| {
            codec::decode_frame(bytes)
                .map(|(env, _)| env.frame_type == FrameType::CommandResponse)
                .unwrap_or(false)
        })
        .expect("binary command response");
    let (_, inner) = codec::decode_frame(bytes).unwrap();
    let response = codec::decode_command_response(&inner).unwrap();
    assert_eq!(response.request_id, "bin-1");
    assert_eq!(response.status, "success");
    assert_eq!(response.data_json, rpc_reply);
}

#[test]
fn keycard_commands_normalize_and_validate_uids() {
    let (mut bus, mut svc, mut link) = new_connected_v0();
    let add = text_command(
        &mut svc,
        &mut bus,
        &mut link,
        "kc-1",
        "keycard_add",
        Json::obj().set("uid", Json::str("04:a1-b2.c3 de")),
    );
    assert_eq!(
        add.get("status").and_then(Json::as_str),
        Some("success"),
        "{add}"
    );
    assert_eq!(
        bus.queued,
        vec![("scooter:keycard".to_string(), b"add:04A1B2C3DE".to_vec())]
    );
    bus.queued.clear();
    let add_labeled = text_command(
        &mut svc,
        &mut bus,
        &mut link,
        "kc-label",
        "keycard_add",
        Json::obj()
            .set("uid", Json::str("04A1B2C3DE"))
            .set("label", Json::str(" Wallet Card ")),
    );
    assert_eq!(
        add_labeled.get("status").and_then(Json::as_str),
        Some("success"),
        "{add_labeled}"
    );
    let settings =
        <MemBus as scootie_bus::StateBus>::state_get(&mut bus, StateKey::Settings).unwrap();
    let labels = settings
        .get("keycard.labels")
        .map(|v| v.to_string())
        .unwrap_or_default();
    assert_eq!(labels, r#"{"04A1B2C3DE":"Wallet Card"}"#);
    bus.queued.clear();
    let remove = text_command(
        &mut svc,
        &mut bus,
        &mut link,
        "kc-2",
        "keycard_remove",
        Json::obj().set("uid", Json::str("9f00:11")),
    );
    assert_eq!(remove.get("status").and_then(Json::as_str), Some("success"));
    assert_eq!(
        bus.queued,
        vec![("scooter:keycard".to_string(), b"remove:9F0011".to_vec())]
    );
    bus.queued.clear();
    for (id, uid) in [
        ("kc-bad-1", "NONE"),
        ("kc-bad-2", "123"),
        ("kc-bad-3", "ZZ"),
        ("kc-bad-4", "00112233445566778899aa"),
        ("kc-bad-5", "A"),
    ] {
        let resp = text_command(
            &mut svc,
            &mut bus,
            &mut link,
            id,
            "keycard_add",
            Json::obj().set("uid", Json::str(uid)),
        );
        assert_eq!(
            resp.get("status").and_then(Json::as_str),
            Some("failed"),
            "{id}"
        );
    }
    assert!(bus.queued.is_empty());
}

#[test]
fn malformed_command_params_fail_without_panicking_and_config_update_stays_rejected() {
    let (mut bus, mut svc, mut link) = new_connected_v0();
    let ping = text_command(&mut svc, &mut bus, &mut link, "ping-1", "ping", Json::obj());
    assert_eq!(ping.get("status").and_then(Json::as_str), Some("success"));
    assert!(
        ping.get("data").is_none(),
        "ordinary commands carry no data"
    );

    for (id, command, params) in [
        ("bad-1", "setting_set", Json::from(5)),
        ("bad-2", "sleep_schedule_set", Json::obj()),
        ("bad-3", "set_destination", Json::obj()),
        ("bad-4", "delete_place", Json::obj()),
        ("bad-5", "create_guest_pass", Json::obj()),
        ("bad-6", "revoke_guest_pass", Json::obj()),
        ("bad-7", "keycard_add", Json::obj()),
        ("bad-8", "not_a_command", Json::obj()),
    ] {
        let resp = text_command(&mut svc, &mut bus, &mut link, id, command, params);
        assert_eq!(
            resp.get("status").and_then(Json::as_str),
            Some("failed"),
            "{id}: {resp}"
        );
    }

    link.push_text(r#"{"type":"config_update","deltas":{},"restart":false}"#);
    svc.pump(&mut bus, &mut link);
    let rejected = link
        .text_sent()
        .into_iter()
        .rev()
        .find(|frame| frame.contains("\"type\":\"command_response\""))
        .unwrap();
    assert!(
        rejected.contains("\"request_id\":\"config_update\""),
        "{rejected}"
    );
    assert!(rejected.contains("\"status\":\"error\""), "{rejected}");
    assert!(
        rejected.contains("remote configuration is unsupported"),
        "{rejected}"
    );
}

fn history_test_dir(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-telemetry-service-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn disabled_cloud_still_records_history_and_ticks_timers() {
    let dir = history_test_dir("disabled");
    let mut bus = MemBus::new();
    bus.set(StateKey::Vehicle, &[("state", "parked")]);
    let mut svc = Service::new(ServiceConfig {
        enabled: false,
        history: Some(HistoryConfig {
            data_dir: dir.clone(),
            boot_id: 0x1234_5678,
        }),
        ..ServiceConfig::default()
    });
    svc.set_wall_ms(1_700_000_000_000);
    svc.set_boottime_ms(5_000);
    let mut link = TestLink::new();
    svc.start(&mut bus).unwrap();
    assert!(bus.registered.iter().any(|m| m == history::RPC_READ));
    assert!(bus.registered.iter().any(|m| m == history::RPC_STATUS));
    assert!(bus.registered.iter().any(|m| m == history::RPC_ACK));
    assert!(bus.registered.iter().any(|m| m == history::RPC_FLUSH));
    assert_eq!(svc.history.as_ref().unwrap().head(), 1);
    assert_eq!(svc.next_deadline(), Some(history::SAMPLE_PARKED_MS));

    svc.advance_to(299_999, &mut bus, &mut link);
    assert_eq!(svc.history.as_ref().unwrap().head(), 1);
    svc.advance_to(300_000, &mut bus, &mut link);
    assert_eq!(svc.history.as_ref().unwrap().head(), 2);
    assert!(link.sent.is_empty(), "cloud is disabled");

    bus.set(StateKey::Vehicle, &[("state", "ready-to-drive")]);
    svc.advance_to(300_001, &mut bus, &mut link);
    svc.pump(&mut bus, &mut link);
    assert_eq!(svc.history.as_ref().unwrap().head(), 3);
    svc.pump(&mut bus, &mut link);
    assert_eq!(
        svc.history.as_ref().unwrap().head(),
        3,
        "the transition records once"
    );

    let page = svc
        .history
        .as_mut()
        .unwrap()
        .read_page(0, 28, 300_001)
        .unwrap();
    assert_eq!(page.count(), 3);
    let first = HistorySample::decode(&page.records).unwrap();
    assert_eq!(first.boot_id, 0x1234_5678);
    assert_eq!(first.boot_seq, 0);
    assert_eq!(first.wall_ms, 1_700_000_000_000);
    assert_eq!(first.boottime_s, 5);
    assert_eq!(first.state, history::STATE_PARKED);
    let third = HistorySample::decode(&page.records[2 * history::RECORD_LEN..]).unwrap();
    assert_eq!(third.boot_seq, 2);
    assert_eq!(third.state, history::STATE_READY_TO_DRIVE);
    assert!(svc.next_deadline().is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn history_bus_rpcs_flush_read_ack_status_and_unavailable() {
    let dir = history_test_dir("rpc");
    let mut bus = MemBus::new();
    bus.set(StateKey::Vehicle, &[("state", "parked")]);
    let mut svc = Service::new(ServiceConfig {
        enabled: false,
        history: Some(HistoryConfig {
            data_dir: dir.clone(),
            boot_id: 0x0a0b_0c0d,
        }),
        ..ServiceConfig::default()
    });
    svc.set_wall_ms(1_700_000_000_000);
    svc.set_boottime_ms(1_000);
    let mut link = TestLink::new();
    svc.start(&mut bus).unwrap();

    let invoke = |call_id: u64, method: &str, payload: Vec<u8>| scootie_bus::client::Invoke {
        call_id,
        method: method.to_string(),
        payload,
    };
    bus.invokes
        .push_back(invoke(1, history::RPC_STATUS, vec![]));
    bus.invokes.push_back(invoke(
        2,
        history::RPC_READ,
        history::encode_read_request(0, 28),
    ));
    bus.invokes.push_back(invoke(3, history::RPC_FLUSH, vec![]));
    bus.invokes
        .push_back(invoke(4, history::RPC_ACK, history::encode_cursor(1)));
    bus.invokes
        .push_back(invoke(5, history::RPC_STATUS, vec![]));
    bus.invokes.push_back(invoke(
        6,
        history::RPC_READ,
        history::encode_read_request(0, 29),
    ));
    svc.pump(&mut bus, &mut link);
    assert_eq!(bus.replies.len(), 6);
    assert!(bus.replies[..5]
        .iter()
        .all(|(_, _, error)| error.is_empty()));

    let status = history::decode_status(&bus.replies[0].1).unwrap();
    assert_eq!(status.head, 1);
    assert_eq!(status.oldest, 0);
    assert_eq!(status.phone_ack, 0);
    let page = history::decode_read_response(&bus.replies[1].1).unwrap();
    assert!(!page.gap);
    assert_eq!(page.cursor, 0);
    assert_eq!(page.next, 1);
    assert_eq!(page.count(), 1);
    assert!(bus.replies[2].1.is_empty());
    assert!(bus.replies[3].1.is_empty());
    let after_ack = history::decode_status(&bus.replies[4].1).unwrap();
    assert_eq!(after_ack.phone_ack, 1);
    assert_eq!(after_ack.oldest, 1);
    assert!(!bus.replies[5].2.is_empty(), "limit > 28 is rejected");

    let mut empty_bus = MemBus::new();
    let mut unavailable = Service::new(ServiceConfig {
        enabled: false,
        ..ServiceConfig::default()
    });
    unavailable.start(&mut empty_bus).unwrap();
    empty_bus
        .invokes
        .push_back(invoke(7, history::RPC_STATUS, vec![]));
    unavailable.pump(&mut empty_bus, &mut link);
    assert_eq!(empty_bus.replies.len(), 1);
    assert!(empty_bus.replies[0].2.contains("unavailable"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v1_cloud_sends_pending_history_and_resends_from_cloud_ack() {
    let dir = history_test_dir("cloud");
    let mut bus = MemBus::new();
    bus.set(StateKey::Vehicle, &[("state", "parked")]);
    let mut svc = Service::new(ServiceConfig {
        server_url: "ws://127.0.0.1:1/ws".into(),
        identifier: "V1".into(),
        token: "t".into(),
        history: Some(HistoryConfig {
            data_dir: dir.clone(),
            boot_id: 0x2222_3333,
        }),
        ..ServiceConfig::default()
    });
    svc.set_wall_ms(1_700_000_000_000);
    svc.set_boottime_ms(1_000);
    let mut link = TestLink::new();
    svc.start(&mut bus).unwrap();
    {
        let history = svc.history.as_mut().unwrap();
        for i in 0..2 {
            history
                .record_sample(
                    0,
                    "parked",
                    HistorySample::default(),
                    1_700_000_000_001 + i,
                    1_000 + i as u64,
                )
                .unwrap();
        }
        assert_eq!(history.head(), 3);
    }

    svc.advance_to(0, &mut bus, &mut link);
    assert_eq!(svc.conn, Conn::AwaitingAuth);
    link.push_text(
        r#"{"type":"auth_response","status":"success","protocol_version":1,"encoding":"binary"}"#,
    );
    svc.pump(&mut bus, &mut link);
    assert!(svc.connected());

    let decode_batches = |link: &TestLink| -> Vec<(u64, Vec<u8>)> {
        link.binary_sent()
            .iter()
            .filter_map(|bytes| {
                let (env, inner) = crate::codec::decode_frame(bytes).ok()?;
                if env.frame_type != crate::codec::FrameType::HistoryBatch {
                    return None;
                }
                let batch = crate::codec::decode_history_batch(&inner).ok()?;
                Some((batch.start_cursor, batch.records))
            })
            .collect()
    };
    let batches = decode_batches(&link);
    assert_eq!(batches.len(), 1, "one pending batch on connect");
    assert_eq!(batches[0].0, 0);
    assert_eq!(batches[0].1.len(), 3 * history::RECORD_LEN);

    let first_record = HistorySample::decode(&batches[0].1).unwrap();
    assert_eq!(first_record.boot_seq, 0);
    let third_record = HistorySample::decode(&batches[0].1[2 * history::RECORD_LEN..]).unwrap();
    assert_eq!(third_record.boot_seq, 2);

    // Server ACK advances cloud_ack and persists metadata.
    link.push_binary(crate::codec::encode_frame(
        crate::codec::FrameType::HistoryAck,
        0,
        0,
        &crate::codec::encode_history_ack(&crate::codec::HistoryAck { end_cursor: 3 }),
    ));
    svc.pump(&mut bus, &mut link);
    assert_eq!(svc.history.as_ref().unwrap().cloud_ack(), 3);

    // New samples are sent from cloud_ack; a reconnect resends from the same
    // unacknowledged cursor.
    {
        let history = svc.history.as_mut().unwrap();
        for i in 0..2 {
            history
                .record_sample(
                    0,
                    "parked",
                    HistorySample::default(),
                    1_700_000_000_100 + i,
                    2_000 + i as u64,
                )
                .unwrap();
        }
    }
    svc.pump(&mut bus, &mut link);
    let batches = decode_batches(&link);
    assert_eq!(batches.len(), 2);
    assert_eq!(batches[1].0, 3);
    assert_eq!(batches[1].1.len(), 2 * history::RECORD_LEN);

    svc.on_disconnect(&mut bus, &mut link, "test drop");
    svc.next_attempt_at = svc.now;
    svc.advance_to(svc.now, &mut bus, &mut link);
    link.push_text(
        r#"{"type":"auth_response","status":"success","protocol_version":1,"encoding":"binary"}"#,
    );
    svc.pump(&mut bus, &mut link);
    let batches = decode_batches(&link);
    let last = batches.last().unwrap();
    assert_eq!(last.0, 3, "unacked tail is resent from cloud_ack");
    assert_eq!(last.1.len(), 2 * history::RECORD_LEN);

    link.push_binary(crate::codec::encode_frame(
        crate::codec::FrameType::HistoryAck,
        0,
        0,
        &crate::codec::encode_history_ack(&crate::codec::HistoryAck { end_cursor: 5 }),
    ));
    svc.pump(&mut bus, &mut link);
    assert_eq!(svc.history.as_ref().unwrap().cloud_ack(), 5);
    let meta = std::fs::read_to_string(dir.join(history::META_FILE)).unwrap();
    let json = crate::json::parse(&meta).unwrap();
    assert_eq!(json.get("cloud_ack").and_then(Json::as_u64), Some(5));
    assert_eq!(json.get("head").and_then(Json::as_u64), Some(5));
    let _ = std::fs::remove_dir_all(&dir);
}
