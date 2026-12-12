//! Outbound surface: the bus keys the service watches and forwards to the
//! nRF, plus verification that the deprecated capability registry is no longer
//! published. Each assertion is the exact frame the protocol vocabulary defines.

use std::collections::VecDeque;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use scootie_bluetooth::cbor::{self, Value};
use scootie_bluetooth::consts::*;
use scootie_bluetooth::link::{LinkError, NrfLink};
use scootie_bluetooth::usock::Decoder;
use scootie_bluetooth::{Config, Service};
use scootie_bus::broker::{Broker, Val};
use scootie_bus::client::Client;
use scootie_bus::settings::Schema;
use scootie_bus::state_keys_capnp::StateKey;

// ------------------------------------------------------------------ helpers

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let base = std::env::temp_dir().join(format!(
            "scootie-bt-outbound-{tag}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();
        TempDir(base)
    }
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static SEQ: AtomicU32 = AtomicU32::new(0);

struct BusFixture {
    client: Client,
    _dir: TempDir,
}

impl BusFixture {
    fn new(tag: &str) -> BusFixture {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = TempDir::new(&format!("{tag}-{n}"));
        let socket = dir.path().join("bus.sock");
        let listener = UnixListener::bind(&socket).expect("bind bus socket");
        let broker = Arc::new(Broker::new(
            Schema::load(),
            dir.path().join("settings.toml"),
        ));
        std::thread::spawn(move || {
            let _ = scootie_bus::broker::serve(broker, listener);
        });
        let client = Client::connect(&socket).expect("connect broker");
        BusFixture { client, _dir: dir }
    }
}

#[derive(Clone, Debug)]
struct Written {
    id: u8,
    msg_type: u16,
    subtype: u16,
    value: Value,
}

/// A scripted transport: records every frame written, decoded back to
/// `(frame id, message type, absolute subtype, value)`.
struct RecordingLink {
    written: Vec<Written>,
    rx: VecDeque<Vec<u8>>,
}

impl RecordingLink {
    fn new() -> RecordingLink {
        RecordingLink {
            written: Vec::new(),
            rx: VecDeque::new(),
        }
    }

    fn frames(&self, msg_type: u16, subtype_abs: u16) -> Vec<&Written> {
        self.written
            .iter()
            .filter(|w| w.msg_type == msg_type && w.subtype == subtype_abs)
            .collect()
    }
}

fn decode_one(bytes: &[u8]) -> Written {
    let id = bytes[2];
    let mut decoder = Decoder::new();
    let mut frames = Vec::new();
    decoder.push(bytes, &mut frames);
    let frame = frames.first().expect("a complete frame");
    let entries = cbor::decode(&frame.payload).expect("CBOR payload");
    let e = entries.first().expect("one entry");
    Written {
        id,
        msg_type: e.msg_type,
        subtype: e.subtype,
        value: e.value.clone(),
    }
}

impl NrfLink for RecordingLink {
    fn open(&mut self) -> Result<(), LinkError> {
        Ok(())
    }
    fn close(&mut self) {}
    fn write(&mut self, bytes: &[u8]) -> Result<(), LinkError> {
        self.written.push(decode_one(bytes));
        Ok(())
    }
    fn read(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        Ok(self.rx.pop_front())
    }
    fn reopen_at_baud(&mut self, _baud: u32) -> Result<(), LinkError> {
        Ok(())
    }
    fn pace(&mut self, _ms: u64) {}
}

// ------------------------------------------------------------------ alarm

#[test]
fn alarm_status_and_trigger_are_forwarded_to_nrf() {
    let fixture = BusFixture::new("alarm");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();

    bus.state_push(
        StateKey::Alarm,
        &[
            ("status".into(), Val::Text("armed".into())),
            ("trigger:source".into(), Val::Text("seatbox".into())),
            ("trigger:timestamp".into(), Val::Text("1700000000".into())),
        ],
    )
    .unwrap();
    svc.pump(&mut bus, &mut link).unwrap();

    let status = link.frames(T_ALARM, T_ALARM + S_ALARM_STATUS);
    assert_eq!(status.len(), 1, "{:#?}", link.written);
    assert_eq!(status[0].id, 0x20);
    assert_eq!(status[0].value, Value::Text("armed".into()));

    // "armed", "level-1-triggered" and "level-2-triggered" arm the motion FSM.
    let armed = link.frames(T_ALARM, T_ALARM + S_ALARM_MOTION_ARMED);
    assert_eq!(armed.len(), 1, "{:#?}", link.written);
    assert_eq!(armed[0].value.as_u64(), Some(1));

    // The alarm service publishes only the source; the timestamp is read back
    // from the same hash and joined with a comma.
    let trigger = link.frames(T_ALARM, T_ALARM + S_ALARM_LAST_TRIGGER);
    assert_eq!(trigger.len(), 1, "{:#?}", link.written);
    assert_eq!(trigger[0].value, Value::Text("seatbox,1700000000".into()));

    // A disarmed state does not arm the accelerometer and does not re-send the
    // timestamp (only `trigger:source` drives that frame).
    bus.state_push(
        StateKey::Alarm,
        &[("status".into(), Val::Text("disarmed".into()))],
    )
    .unwrap();
    svc.pump(&mut bus, &mut link).unwrap();
    let status = link.frames(T_ALARM, T_ALARM + S_ALARM_STATUS);
    assert_eq!(status.len(), 2, "{:#?}", link.written);
    assert_eq!(status[1].value, Value::Text("disarmed".into()));
    let armed = link.frames(T_ALARM, T_ALARM + S_ALARM_MOTION_ARMED);
    assert_eq!(armed.len(), 2, "{:#?}", link.written);
    assert_eq!(armed[1].value.as_u64(), Some(0));
    assert_eq!(
        link.frames(T_ALARM, T_ALARM + S_ALARM_LAST_TRIGGER).len(),
        1
    );
}

#[test]
fn alarm_trigger_survives_a_missing_timestamp() {
    let fixture = BusFixture::new("alarm-ts");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();

    bus.state_push(
        StateKey::Alarm,
        &[("trigger:source".into(), Val::Text("shock".into()))],
    )
    .unwrap();
    svc.pump(&mut bus, &mut link).unwrap();

    let trigger = link.frames(T_ALARM, T_ALARM + S_ALARM_LAST_TRIGGER);
    assert_eq!(trigger.len(), 1, "{:#?}", link.written);
    assert_eq!(trigger[0].value, Value::Text("shock,".into()));
}

// ------------------------------------------------------------------ wake timer

#[test]
fn wake_timer_seconds_are_programmed() {
    let fixture = BusFixture::new("wake");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();

    bus.state_push(
        StateKey::PowerManager,
        &[("wake-timer-seconds".into(), Val::Text("600".into()))],
    )
    .unwrap();
    svc.pump(&mut bus, &mut link).unwrap();

    let frames = link.frames(T_POWER_MANAGEMENT, T_POWER_MANAGEMENT + S_PM_WAKE_TIMER_SET);
    assert_eq!(frames.len(), 1, "{:#?}", link.written);
    assert_eq!(frames[0].id, 0x00);
    assert_eq!(frames[0].value.as_i64(), Some(600));

    // A value that does not parse as seconds is logged and sends no frame.
    bus.state_push(
        StateKey::PowerManager,
        &[("wake-timer-seconds".into(), Val::Text("soon".into()))],
    )
    .unwrap();
    svc.pump(&mut bus, &mut link).unwrap();
    let frames = link.frames(T_POWER_MANAGEMENT, T_POWER_MANAGEMENT + S_PM_WAKE_TIMER_SET);
    assert_eq!(frames.len(), 1, "{:#?}", link.written);
}

// ------------------------------------------------------------------ PIN removal

#[test]
fn clearing_ble_pin_code_sends_remove_frame() {
    let fixture = BusFixture::new("pin");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();

    // A displayed PIN is mirrored onto the bus, not back onto the wire.
    bus.state_push(
        StateKey::Ble,
        &[("pin-code".into(), Val::Text("123456".into()))],
    )
    .unwrap();
    svc.pump(&mut bus, &mut link).unwrap();
    assert!(
        link.frames(
            T_BLE_PARAM + S_BLE_PIN_REMOVE,
            T_BLE_PARAM + S_BLE_PIN_REMOVE
        )
        .is_empty(),
        "{:#?}",
        link.written
    );

    // Clearing it asks the nRF to drop the pairing PIN.
    bus.state_push(
        StateKey::Ble,
        &[("pin-code".into(), Val::Text(String::new()))],
    )
    .unwrap();
    svc.pump(&mut bus, &mut link).unwrap();

    let abs = T_BLE_PARAM + S_BLE_PIN_REMOVE;
    let frames = link.frames(abs, abs);
    assert_eq!(frames.len(), 1, "{:#?}", link.written);
    assert_eq!(frames[0].id, 0x83);
    assert_eq!(frames[0].value.as_u64(), Some(1));
}

// ------------------------------------------------------------------ capabilities

// The removed `system.capabilities` command registry (and its extended-command
// strings) is deleted with the extended-command router; the phone learns the
// method table from `session.capabilities` on the tunnel instead.
#[test]
fn deprecated_capability_registry_is_not_published() {
    let fixture = BusFixture::new("caps");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    let mut link = RecordingLink::new();

    bus.state_push(
        StateKey::System,
        &[("nrf-fw-version".into(), Val::Text("v2.8.0".into()))],
    )
    .unwrap();
    svc.start(0, &mut bus, &mut link).unwrap();

    let system = bus.state_get(StateKey::System).unwrap();
    assert!(
        !system.contains_key("capabilities"),
        "the extended capability string is gone: {:?}",
        system.get("capabilities")
    );
}
