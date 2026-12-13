//! Suspend and reset lifecycle. The power-manager ACK downshifts the
//! link (wire-silently) before the suspend is confirmed, resume renegotiates
//! the fast link, and an nRF reset re-initialises *and* renegotiates.
//!
//! The service is not mocked: these tests run it against a real in-process
//! broker and a recording wire double, the same seam the harness uses.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use scootie_bluetooth::cbor::{self, Value};
use scootie_bluetooth::consts::*;
use scootie_bluetooth::link::{LinkError, NrfLink};
use scootie_bluetooth::usock::{self, Decoder};
use scootie_bluetooth::{Config, Service};
use scootie_bus::broker::{self, Broker, Val};
use scootie_bus::client::Client;
use scootie_bus::settings::Schema;
use scootie_bus::state_keys_capnp::StateKey;

// ------------------------------------------------------------------ test bus

struct TestBus {
    dir: PathBuf,
    socket: PathBuf,
    client: Client,
}

impl TestBus {
    fn new(tag: &str) -> TestBus {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "scootie-bt-suspend-reset-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("bus.sock");
        let broker = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
        broker.seed_settings().unwrap();
        let listener = broker::bind(&socket).unwrap();
        std::thread::spawn(move || {
            let _ = broker::serve(broker, listener);
        });
        let client = Client::connect(&socket).unwrap();
        TestBus {
            dir,
            socket,
            client,
        }
    }
}

impl Drop for TestBus {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

// ------------------------------------------------------------------ wire double

/// A scripted transport that records every frame and reopen. `on_reopen` runs
/// at the exact moment the port is retuned, which is how ordering against bus
/// writes is asserted.
struct RecordingLink {
    written: Vec<(u16, u16, Value)>,
    reopens: Vec<u32>,
    rx: VecDeque<Vec<u8>>,
    on_reopen: Option<Box<dyn FnMut()>>,
}

impl RecordingLink {
    fn new() -> RecordingLink {
        RecordingLink {
            written: Vec::new(),
            reopens: Vec::new(),
            rx: VecDeque::new(),
            on_reopen: None,
        }
    }

    fn count(&self, msg_type: u16, subtype_abs: u16) -> usize {
        self.written
            .iter()
            .filter(|(ty, sub, _)| *ty == msg_type && *sub == subtype_abs)
            .count()
    }
}

fn decode_one(bytes: &[u8]) -> (u16, u16, Value) {
    let mut decoder = Decoder::new();
    let mut frames = Vec::new();
    decoder.push(bytes, &mut frames);
    let frame = frames.first().expect("a complete frame");
    let entries = cbor::decode(&frame.payload).expect("CBOR payload");
    let e = entries.first().expect("one entry");
    (e.msg_type, e.subtype, e.value.clone())
}

impl NrfLink for RecordingLink {
    fn open(&mut self) -> Result<(), LinkError> {
        Ok(())
    }
    fn close(&mut self) {}
    fn write(&mut self, bytes: &[u8]) -> Result<(), LinkError> {
        let (ty, sub, value) = decode_one(bytes);
        self.written.push((ty, sub, value));
        Ok(())
    }
    fn read(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        Ok(self.rx.pop_front())
    }
    fn reopen_at_baud(&mut self, baud: u32) -> Result<(), LinkError> {
        self.reopens.push(baud);
        if let Some(hook) = &mut self.on_reopen {
            hook();
        }
        Ok(())
    }
    fn pace(&mut self, _ms: u64) {}
}

/// Encode one decoded frame for the wire (the subtype is relative; the CBOR
/// encoder adds the message type).
fn frame(msg_type: u16, subtype: u16, value: &Value) -> Vec<u8> {
    let payload = cbor::encode(msg_type, subtype, value);
    usock::encode_frame((msg_type & 0xFF) as u8, &payload).unwrap()
}

/// Drive CAPS → BAUD_SET → reopen → PING to the verified 1 Mbaud keepalive.
fn negotiate(svc: &mut Service, bus: &mut Client, link: &mut RecordingLink) {
    svc.start(0, bus, link).unwrap();
    assert_eq!(svc.link_manager().current_baud(), LINK_BAUD_DEFAULT);

    link.rx.push_back(frame(
        T_LINK,
        S_LINK_CAPS,
        &Value::U64(LINK_CAP_BAUD_1M as u64),
    ));
    svc.pump(bus, link).unwrap();
    assert_eq!(link.count(T_LINK, T_LINK + S_LINK_BAUD_SET), 1);

    link.rx.push_back(frame(
        T_LINK,
        S_LINK_BAUD_SET,
        &Value::U64(LINK_BAUD_FAST as u64),
    ));
    svc.pump(bus, link).unwrap();
    assert_eq!(svc.link_manager().current_baud(), LINK_BAUD_FAST);

    let nonce = link
        .written
        .iter()
        .rev()
        .find(|(ty, sub, _)| *ty == T_LINK && *sub == T_LINK + S_LINK_PING)
        .and_then(|(_, _, v)| v.as_u64())
        .expect("the upshift sends a PING");
    link.rx
        .push_back(frame(T_LINK, S_LINK_PING, &Value::U64(nonce)));
    svc.pump(bus, link).unwrap();
    assert_eq!(link.count(T_LINK, T_LINK + S_LINK_PING), 1);
}

/// Drive the handshake up to the post-upshift PING still awaiting its echo.
fn negotiate_to_ping(svc: &mut Service, bus: &mut Client, link: &mut RecordingLink) {
    svc.start(0, bus, link).unwrap();
    link.rx.push_back(frame(
        T_LINK,
        S_LINK_CAPS,
        &Value::U64(LINK_CAP_BAUD_1M as u64),
    ));
    svc.pump(bus, link).unwrap();
    link.rx.push_back(frame(
        T_LINK,
        S_LINK_BAUD_SET,
        &Value::U64(LINK_BAUD_FAST as u64),
    ));
    svc.pump(bus, link).unwrap();
    assert_eq!(svc.link_manager().current_baud(), LINK_BAUD_FAST);
    assert_eq!(link.count(T_LINK, T_LINK + S_LINK_PING), 1);
}

/// Deliver the power-manager ACK that confirms the suspending state.
fn ack_suspend(svc: &mut Service, bus: &mut Client, link: &mut RecordingLink) {
    link.rx
        .push_back(frame(T_POWER_MANAGEMENT, S_PM_STATE, &Value::U64(0)));
    svc.pump(bus, link).unwrap();
}

#[test]
fn suspend_ack_downshifts_before_publishing_power_state_sent() {
    let mut bus = TestBus::new("suspend");
    let mut probe = Client::connect(&bus.socket).unwrap();
    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();
    link.on_reopen = Some(Box::new(move || {
        let state = probe.state_get(StateKey::PowerManager).unwrap();
        assert!(
            !state.contains_key("power-state-sent"),
            "power-state-sent was published before the downshift"
        );
    }));

    negotiate(&mut svc, &mut bus.client, &mut link);
    let before = link.written.len();

    ack_suspend(&mut svc, &mut bus.client, &mut link);

    // Wire-silent downshift: the ACK itself writes nothing.
    assert_eq!(
        link.written.len(),
        before,
        "the suspend ACK wrote frames: {:?}",
        &link.written[before..]
    );
    assert_eq!(svc.link_manager().current_baud(), LINK_BAUD_DEFAULT);
    assert_eq!(link.reopens.last(), Some(&LINK_BAUD_DEFAULT));
    assert_eq!(
        link.reopens
            .iter()
            .filter(|b| **b == LINK_BAUD_FAST)
            .count(),
        1
    );

    let state = bus.client.state_get(StateKey::PowerManager).unwrap();
    assert_eq!(
        state.get("power-state-sent"),
        Some(&Val::Text("suspending".to_string()))
    );
}

#[test]
fn suspend_ack_during_verify_clears_ping_and_resume_renegotiates() {
    let mut bus = TestBus::new("suspend-verify");
    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();

    negotiate_to_ping(&mut svc, &mut bus.client, &mut link);
    let pings = link.count(T_LINK, T_LINK + S_LINK_PING);
    let downshift_at = link.written.len();

    ack_suspend(&mut svc, &mut bus.client, &mut link);
    assert_eq!(svc.link_manager().current_baud(), LINK_BAUD_DEFAULT);

    // The verify deadline must not resurrect the PING at the boot baud.
    svc.advance_to(1_000, &mut bus.client, &mut link);
    assert_eq!(
        link.count(T_LINK, T_LINK + S_LINK_PING),
        pings,
        "a PING went out after the downshift: {:?}",
        &link.written[downshift_at..]
    );

    // The stale verify op must not suppress the resume negotiation probe.
    bus.client
        .state_push(
            StateKey::PowerManager,
            &[("state".to_string(), Val::Text("running".to_string()))],
        )
        .unwrap();
    let caps_before = link.count(T_LINK, T_LINK + S_LINK_CAPS);
    svc.pump(&mut bus.client, &mut link).unwrap();
    assert_eq!(
        link.count(T_LINK, T_LINK + S_LINK_CAPS),
        caps_before + 1,
        "resume did not write the CAPS probe: {:?}",
        &link.written[caps_before..]
    );
    assert_eq!(link.count(T_LINK, T_LINK + S_LINK_PING), pings);
}

#[test]
fn running_renegotiates_after_stream_enable() {
    let mut bus = TestBus::new("resume");
    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();

    negotiate(&mut svc, &mut bus.client, &mut link);
    ack_suspend(&mut svc, &mut bus.client, &mut link);
    assert_eq!(svc.link_manager().current_baud(), LINK_BAUD_DEFAULT);

    bus.client
        .state_push(
            StateKey::PowerManager,
            &[("state".to_string(), Val::Text("running".to_string()))],
        )
        .unwrap();
    svc.pump(&mut bus.client, &mut link).unwrap();

    let enable = link
        .written
        .iter()
        .rposition(|(ty, sub, _)| {
            *ty == T_DATA_STREAM && *sub == T_DATA_STREAM + S_DATA_STREAM_ENABLE
        })
        .expect("stream enable");
    let sync = link
        .written
        .iter()
        .rposition(|(ty, sub, _)| {
            *ty == T_DATA_STREAM && *sub == T_DATA_STREAM + S_DATA_STREAM_SYNC
        })
        .expect("stream sync");
    let caps = link
        .written
        .iter()
        .rposition(|(ty, sub, _)| *ty == T_LINK && *sub == T_LINK + S_LINK_CAPS)
        .expect("resume negotiation probe");
    assert!(enable < sync, "sync must follow enable");
    assert!(sync < caps, "CAPS must follow the stream restart");

    // The rest of the handshake follows the probe.
    link.rx.push_back(frame(
        T_LINK,
        S_LINK_CAPS,
        &Value::U64(LINK_CAP_BAUD_1M as u64),
    ));
    svc.pump(&mut bus.client, &mut link).unwrap();
    let baud_set = link
        .written
        .iter()
        .rposition(|(ty, sub, _)| *ty == T_LINK && *sub == T_LINK + S_LINK_BAUD_SET)
        .expect("BAUD_SET after CAPS");
    assert!(caps < baud_set);

    link.rx.push_back(frame(
        T_LINK,
        S_LINK_BAUD_SET,
        &Value::U64(LINK_BAUD_FAST as u64),
    ));
    svc.pump(&mut bus.client, &mut link).unwrap();
    let ping = link
        .written
        .iter()
        .rposition(|(ty, sub, _)| *ty == T_LINK && *sub == T_LINK + S_LINK_PING)
        .expect("PING after reopen");
    assert!(baud_set < ping);
    assert_eq!(svc.link_manager().current_baud(), LINK_BAUD_FAST);
}

#[test]
fn reset_reinit_starts_negotiation() {
    let mut bus = TestBus::new("reset");
    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();

    let payload = cbor::encode(
        T_BLE_DEBUG,
        S_DEBUG_RESET_INFO - T_BLE_DEBUG,
        &Value::Array(vec![Value::U64(1), Value::U64(2)]),
    );
    svc.handle_frame(T_BLE_DEBUG as u8, &payload, &mut bus.client, &mut link)
        .unwrap();

    assert_eq!(svc.link_manager().current_baud(), LINK_BAUD_DEFAULT);
    assert_eq!(
        link.written.last(),
        Some(&(T_LINK, T_LINK + S_LINK_CAPS, Value::U64(0))),
        "re-init must end with a negotiation probe: {:?}",
        link.written
    );
    assert!(link.count(T_DATA_STREAM, T_DATA_STREAM + S_DATA_STREAM_ENABLE) >= 2);
}

#[test]
fn wakeup_seq_recovers_stream_and_link_even_when_running_is_never_observed() {
    let mut bus = TestBus::new("wakeup-seq");
    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();

    negotiate(&mut svc, &mut bus.client, &mut link);
    ack_suspend(&mut svc, &mut bus.client, &mut link);
    assert_eq!(svc.link_manager().current_baud(), LINK_BAUD_DEFAULT);

    // Fast wake: power-manager jumped straight to suspending-pending without
    // bluetooth observing "running", incrementing wakeup-seq to "1".
    let before = link.written.len();
    bus.client
        .state_push(
            StateKey::PowerManager,
            &[
                (
                    "state".to_string(),
                    Val::Text("suspending-pending".to_string()),
                ),
                ("wakeup-seq".to_string(), Val::Text("1".to_string())),
            ],
        )
        .unwrap();
    svc.pump(&mut bus.client, &mut link).unwrap();

    let after = &link.written[before..];
    let enable = after
        .iter()
        .position(|(ty, sub, val)| {
            *ty == T_DATA_STREAM
                && *sub == T_DATA_STREAM + S_DATA_STREAM_ENABLE
                && val.as_u64() == Some(1)
        })
        .expect("wakeup-seq must re-enable data stream");
    let sync = after
        .iter()
        .position(|(ty, sub, val)| {
            *ty == T_DATA_STREAM
                && *sub == T_DATA_STREAM + S_DATA_STREAM_SYNC
                && val.as_u64() == Some(1)
        })
        .expect("wakeup-seq must sync data stream");
    let caps = after
        .iter()
        .position(|(ty, sub, _)| *ty == T_LINK && *sub == T_LINK + S_LINK_CAPS)
        .expect("wakeup-seq must restart 1 Mbaud negotiation");
    assert!(enable < sync && sync < caps, "order: {after:?}");

    // Observing "running" later for the same wakeup-seq must NOT duplicate recovery.
    let before_running = link.written.len();
    bus.client
        .state_push(
            StateKey::PowerManager,
            &[("state".to_string(), Val::Text("running".to_string()))],
        )
        .unwrap();
    svc.pump(&mut bus.client, &mut link).unwrap();
    let running_writes = &link.written[before_running..];
    assert!(
        !running_writes.iter().any(
            |(ty, sub, _)| *ty == T_DATA_STREAM && *sub == T_DATA_STREAM + S_DATA_STREAM_ENABLE
        ),
        "must not duplicate stream enable for same wakeup-seq: {running_writes:?}"
    );

    // RTC wake jumping straight to suspending-imminent with wakeup-seq = "2"
    // must still end with stream enabled and negotiation started.
    ack_suspend(&mut svc, &mut bus.client, &mut link);
    let before_rtc = link.written.len();
    bus.client
        .state_push(
            StateKey::PowerManager,
            &[
                (
                    "state".to_string(),
                    Val::Text("suspending-imminent".to_string()),
                ),
                ("wakeup-seq".to_string(), Val::Text("2".to_string())),
            ],
        )
        .unwrap();
    svc.pump(&mut bus.client, &mut link).unwrap();
    let rtc_writes = &link.written[before_rtc..];
    let last_enable = rtc_writes
        .iter()
        .rev()
        .find(|(ty, sub, _)| *ty == T_DATA_STREAM && *sub == T_DATA_STREAM + S_DATA_STREAM_ENABLE)
        .and_then(|(_, _, v)| v.as_u64());
    assert_eq!(
        last_enable,
        Some(1),
        "RTC wakeup-seq must leave stream enabled: {rtc_writes:?}"
    );
    assert!(
        rtc_writes
            .iter()
            .any(|(ty, sub, _)| *ty == T_LINK && *sub == T_LINK + S_LINK_CAPS),
        "RTC wakeup-seq must probe 1 Mbaud negotiation: {rtc_writes:?}"
    );
}

#[test]
fn wakeup_seq_and_running_in_same_poll_recover_only_once() {
    let mut bus = TestBus::new("wakeup-seq-dedup");
    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();

    negotiate(&mut svc, &mut bus.client, &mut link);
    ack_suspend(&mut svc, &mut bus.client, &mut link);

    let before = link.written.len();
    bus.client
        .state_push(
            StateKey::PowerManager,
            &[
                ("state".to_string(), Val::Text("running".to_string())),
                ("wakeup-seq".to_string(), Val::Text("1".to_string())),
            ],
        )
        .unwrap();
    svc.pump(&mut bus.client, &mut link).unwrap();

    let writes = &link.written[before..];
    let enables = writes
        .iter()
        .filter(|(ty, sub, v)| {
            *ty == T_DATA_STREAM
                && *sub == T_DATA_STREAM + S_DATA_STREAM_ENABLE
                && v.as_u64() == Some(1)
        })
        .count();
    let syncs = writes
        .iter()
        .filter(|(ty, sub, v)| {
            *ty == T_DATA_STREAM
                && *sub == T_DATA_STREAM + S_DATA_STREAM_SYNC
                && v.as_u64() == Some(1)
        })
        .count();
    assert_eq!(enables, 1, "expected exactly one stream enable: {writes:?}");
    assert_eq!(syncs, 1, "expected exactly one stream sync: {writes:?}");
}

#[test]
fn hibernating_states_send_nrf_frames_and_ack_power_state_sent() {
    let cases = [
        ("hibernating", HIBERNATION_L1),
        ("hibernating-manual", HIBERNATION_L1),
        ("hibernating-timer", HIBERNATION_L1),
        ("hibernating-for", HIBERNATION_L1),
        ("hibernating-l2", HIBERNATION_L2),
    ];
    for (state, expected_level) in cases {
        let mut bus = TestBus::new(state);
        let mut svc = Service::new(Config::default());
        let mut link = RecordingLink::new();
        svc.start(0, &mut bus.client, &mut link).unwrap();

        let before = link.written.len();
        bus.client
            .state_push(
                StateKey::PowerManager,
                &[
                    ("power-state-sent".to_string(), Val::Text(String::new())),
                    ("state".to_string(), Val::Text(state.to_string())),
                ],
            )
            .unwrap();
        svc.pump(&mut bus.client, &mut link).unwrap();

        let writes = &link.written[before..];
        assert_eq!(
            writes,
            &[
                (
                    T_POWER_MANAGEMENT,
                    T_POWER_MANAGEMENT + S_PM_STATE,
                    Value::U64(2)
                ),
                (
                    T_DATA_STREAM,
                    T_DATA_STREAM + S_DATA_STREAM_ENABLE,
                    Value::U64(0)
                ),
                (
                    T_POWER_MANAGEMENT,
                    T_POWER_MANAGEMENT + S_PM_POWER_REQUEST,
                    Value::U64(u64::from(expected_level)),
                ),
            ],
            "wrong nRF frames for {state}"
        );

        let pm = bus.client.state_get(StateKey::PowerManager).unwrap();
        assert_eq!(
            pm.get("power-state-sent"),
            Some(&Val::Text(state.to_string())),
            "power-state-sent must ACK exact hibernation state {state}"
        );
    }
}

#[test]
fn startup_and_shutdown_clear_owned_inhibitors_without_touching_others() {
    let mut bus = TestBus::new("inhibitors-h4");
    for stale in [
        "ble-files",
        "ble-files:delay",
        "ble-ota",
        "ble-ota:suspend-only",
        "ble-dfu",
        "ble-dfu:block",
    ] {
        bus.client.set_add("power:inhibits", stale).unwrap();
    }
    bus.client
        .set_add("power:inhibits", "scootie-modem")
        .unwrap();
    bus.client
        .set_add("power:inhibits", "battery-service:0")
        .unwrap();

    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();
    svc.start(0, &mut bus.client, &mut link).unwrap();

    let remaining = bus.client.set_all("power:inhibits").unwrap();
    for stale in [
        "ble-files",
        "ble-files:delay",
        "ble-ota",
        "ble-ota:suspend-only",
        "ble-dfu",
        "ble-dfu:block",
    ] {
        assert!(
            !remaining.iter().any(|m| m == stale),
            "start() leaked stale inhibitor {stale}: {remaining:?}"
        );
    }
    assert!(remaining.iter().any(|m| m == "scootie-modem"));
    assert!(remaining.iter().any(|m| m == "battery-service:0"));

    // Re-add bluetooth-owned inhibitors (simulating active files/OTA/DFU) and shut down.
    for active in ["ble-files", "ble-ota", "ble-dfu", "ble-ota:suspend-only"] {
        bus.client.set_add("power:inhibits", active).unwrap();
    }
    svc.shutdown(&mut bus.client, &mut link);

    let after_shutdown = bus.client.set_all("power:inhibits").unwrap();
    for active in ["ble-files", "ble-ota", "ble-dfu", "ble-ota:suspend-only"] {
        assert!(
            !after_shutdown.iter().any(|m| m == active),
            "shutdown() leaked inhibitor {active}: {after_shutdown:?}"
        );
    }
    assert!(after_shutdown.iter().any(|m| m == "scootie-modem"));
    assert!(after_shutdown.iter().any(|m| m == "battery-service:0"));
}

#[test]
fn wakeup_seq_seeded_at_start_and_cleared_on_suspending_imminent_abort() {
    let mut bus = TestBus::new("wakeup-seq-edge");
    // Pre-existing wakeup-seq from prior wakes before a bluetooth restart.
    bus.client
        .state_push(
            StateKey::PowerManager,
            &[
                (
                    "state".to_string(),
                    Val::Text("suspending-pending".to_string()),
                ),
                ("wakeup-seq".to_string(), Val::Text("5".to_string())),
            ],
        )
        .unwrap();
    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();
    svc.start(0, &mut bus.client, &mut link).unwrap();

    // start() ran init_sequence (one enable=0, one enable=1) and one negotiation
    // probe; pre-existing wakeup-seq="5" must NOT emit a second enable=1.
    let init_enables = link
        .written
        .iter()
        .filter(|(ty, sub, v)| {
            *ty == T_DATA_STREAM
                && *sub == T_DATA_STREAM + S_DATA_STREAM_ENABLE
                && v.as_u64() == Some(1)
        })
        .count();
    assert_eq!(
        init_enables, 1,
        "start() must seed wakeup-seq without duplicating recovery"
    );

    // Wake #6 triggers recovery.
    let before_6 = link.written.len();
    bus.client
        .state_push(
            StateKey::PowerManager,
            &[("wakeup-seq".to_string(), Val::Text("6".to_string()))],
        )
        .unwrap();
    svc.pump(&mut bus.client, &mut link).unwrap();
    assert!(
        link.written[before_6..].iter().any(|(ty, sub, v)| {
            *ty == T_DATA_STREAM
                && *sub == T_DATA_STREAM + S_DATA_STREAM_ENABLE
                && v.as_u64() == Some(1)
        }),
        "wakeup-seq=6 must trigger post-wake recovery"
    );

    // Entering suspending-imminent turns the stream off; aborting back to
    // running (with the SAME wakeup-seq="6") must re-enable the stream.
    bus.client
        .state_push(
            StateKey::PowerManager,
            &[(
                "state".to_string(),
                Val::Text("suspending-imminent".to_string()),
            )],
        )
        .unwrap();
    svc.pump(&mut bus.client, &mut link).unwrap();

    let before_abort = link.written.len();
    bus.client
        .state_push(
            StateKey::PowerManager,
            &[("state".to_string(), Val::Text("running".to_string()))],
        )
        .unwrap();
    svc.pump(&mut bus.client, &mut link).unwrap();
    assert!(
        link.written[before_abort..].iter().any(|(ty, sub, v)| {
            *ty == T_DATA_STREAM
                && *sub == T_DATA_STREAM + S_DATA_STREAM_ENABLE
                && v.as_u64() == Some(1)
        }),
        "aborting from suspending-imminent back to running must re-enable stream"
    );
}

#[test]
fn hibernating_write_failure_does_not_publish_power_state_sent() {
    struct FailOnPowerRequest {
        inner: RecordingLink,
    }
    impl NrfLink for FailOnPowerRequest {
        fn open(&mut self) -> Result<(), LinkError> {
            self.inner.open()
        }
        fn close(&mut self) {
            self.inner.close()
        }
        fn write(&mut self, bytes: &[u8]) -> Result<(), LinkError> {
            let (ty, sub, _) = decode_one(bytes);
            if ty == T_POWER_MANAGEMENT && sub == T_POWER_MANAGEMENT + S_PM_POWER_REQUEST {
                return Err(LinkError("simulated uart write failure".into()));
            }
            self.inner.write(bytes)
        }
        fn read(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
            self.inner.read()
        }
        fn reopen_at_baud(&mut self, baud: u32) -> Result<(), LinkError> {
            self.inner.reopen_at_baud(baud)
        }
        fn pace(&mut self, ms: u64) {
            self.inner.pace(ms)
        }
    }

    let mut bus = TestBus::new("hibernate-fail");
    let mut svc = Service::new(Config::default());
    let mut link = FailOnPowerRequest {
        inner: RecordingLink::new(),
    };
    svc.start(0, &mut bus.client, &mut link).unwrap();

    bus.client
        .state_push(
            StateKey::PowerManager,
            &[
                ("power-state-sent".to_string(), Val::Text(String::new())),
                (
                    "state".to_string(),
                    Val::Text("hibernating-for".to_string()),
                ),
            ],
        )
        .unwrap();
    assert!(svc.pump(&mut bus.client, &mut link).is_err());

    let pm = bus.client.state_get(StateKey::PowerManager).unwrap();
    assert_eq!(
        pm.get("power-state-sent"),
        Some(&Val::Text(String::new())),
        "power-state-sent must not be published if HIBERNATION_L1 failed to transmit"
    );
}

#[test]
fn cold_boot_upshift_with_running_state_does_not_loop_rtc_requests() {
    let mut bus = TestBus::new("cold-boot-rtc-loop");
    // On a fresh boot before any suspend/resume, power-manager publishes
    // state=running with no wakeup-seq.
    bus.client
        .state_push(
            StateKey::PowerManager,
            &[("state".to_string(), Val::Text("running".to_string()))],
        )
        .unwrap();

    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();
    negotiate(&mut svc, &mut bus.client, &mut link);
    assert_eq!(svc.link_manager().current_baud(), LINK_BAUD_FAST);

    // Complete the PING verify so the upshift settles and triggers the
    // post-negotiation RTC request + cached state resync.
    let ping_nonce = link
        .written
        .iter()
        .rev()
        .find_map(|(ty, sub, v)| {
            (*ty == T_LINK && *sub == T_LINK + S_LINK_PING)
                .then(|| v.as_u64())
                .flatten()
        })
        .expect("upshift PING");
    link.rx
        .push_back(frame(T_LINK, S_LINK_PING, &Value::U64(ping_nonce)));
    svc.pump(&mut bus.client, &mut link).unwrap();

    let rtc_after_upshift = link.count(T_RTC, T_RTC + S_RTC_GET);
    assert_eq!(
        rtc_after_upshift, 1,
        "expected exactly one RTC request on upshift"
    );

    // Advancing across subsequent ticks must NOT re-enter negotiation or
    // re-request the retained clock every 500 ms.
    for tick in 1..=10 {
        svc.advance_to(tick * 500, &mut bus.client, &mut link);
    }
    assert_eq!(
        link.count(T_RTC, T_RTC + S_RTC_GET),
        1,
        "cold-boot running state must not loop RTC requests across ticks"
    );
}

#[test]
fn suspending_silences_data_stream_before_pm_state() {
    let mut bus = TestBus::new("suspend-silence");
    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();
    svc.start(0, &mut bus.client, &mut link).unwrap();

    let before = link.written.len();
    bus.client
        .state_push(
            StateKey::PowerManager,
            &[("state".to_string(), Val::Text("suspending".to_string()))],
        )
        .unwrap();
    svc.pump(&mut bus.client, &mut link).unwrap();

    let writes = &link.written[before..];
    assert_eq!(
        writes,
        &[
            (
                T_DATA_STREAM,
                T_DATA_STREAM + S_DATA_STREAM_ENABLE,
                Value::U64(0),
            ),
            (
                T_POWER_MANAGEMENT,
                T_POWER_MANAGEMENT + S_PM_STATE,
                Value::U64(0),
            ),
        ]
    );
}

#[test]
fn accel_hibernate_wake_writes_durable_boottime_stamp() {
    let mut bus = TestBus::new("accel-wake-boottime");
    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();
    svc.start(0, &mut bus.client, &mut link).unwrap();

    link.rx.push_back(frame(
        T_ACCELEROMETER,
        S_ACCEL_WAKE_HIBERNATION,
        &Value::U64(1),
    ));
    svc.pump(&mut bus.client, &mut link).unwrap();

    let motion = bus.client.state_get(StateKey::Motion).unwrap();
    let stamp = motion
        .get("wake-cause-boottime-ms")
        .expect("wake-cause-boottime-ms must be written on hibernation accel wake");
    assert!(
        stamp.to_string().parse::<u64>().is_ok(),
        "expected numeric boottime ms, got {stamp:?}"
    );
}
