//! The init-sequence host-session handshake (frame 2) and the external
//! temperature stream. The whole request frame (id, both CRCs and payload) is
//! pinned; CBOR maps are unordered, so the peer identifies the two inner keys by
//! their absolute ids. The ACK is matched by pending nonce without blocking the
//! run loop.

use std::collections::VecDeque;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use scootie_bluetooth::cbor::{self, Value};
use scootie_bluetooth::consts::*;
use scootie_bluetooth::link::{LinkError, NrfLink};
use scootie_bluetooth::service::host_session_nonce_from;
use scootie_bluetooth::{Config, Service};
use scootie_bus::broker::{Broker, Val};
use scootie_bus::client::Client;
use scootie_bus::settings::Schema;
use scootie_bus::state_keys_capnp::StateKey;

// ------------------------------------------------------------------ fixture

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let base = std::env::temp_dir().join(format!(
            "scootie-bt-handshake-{tag}-{}-{:?}",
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

/// Records every complete frame the service writes, raw.
struct RawLink {
    written: Vec<Vec<u8>>,
    clock: u64,
    rx: VecDeque<Vec<u8>>,
    /// How many times the run loop pulled from the link. `start` must leave
    /// this at zero: the init sequence never waits for the ACK.
    reads: usize,
}

impl RawLink {
    fn new() -> RawLink {
        RawLink {
            written: Vec::new(),
            clock: 0,
            rx: VecDeque::new(),
            reads: 0,
        }
    }

    /// The one complete frame written with `msg_type`'s frame id, framing
    /// included.
    fn raw_frame(&self, msg_type: u16) -> &[u8] {
        self.written
            .iter()
            .find(|w| w.get(2) == Some(&((msg_type & 0xff) as u8)))
            .map(Vec::as_slice)
            .unwrap_or_else(|| panic!("no frame with id {msg_type:#06x} written"))
    }

    /// Payloads of the frames with `msg_type`, in write order.
    fn payloads(&self, msg_type: u16) -> Vec<Vec<u8>> {
        let mut decoder = scootie_bluetooth::usock::Decoder::new();
        let mut out = Vec::new();
        for raw in &self.written {
            let mut frames = Vec::new();
            decoder.push(raw, &mut frames);
            for f in frames {
                let Ok(entries) = cbor::decode(&f.payload) else {
                    continue;
                };
                if entries.first().map(|e| e.msg_type) == Some(msg_type) {
                    out.push(f.payload.clone());
                }
            }
        }
        out
    }
}

impl NrfLink for RawLink {
    fn open(&mut self) -> Result<(), LinkError> {
        Ok(())
    }
    fn close(&mut self) {}
    fn write(&mut self, bytes: &[u8]) -> Result<(), LinkError> {
        self.written.push(bytes.to_vec());
        Ok(())
    }
    fn read(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
        self.reads += 1;
        Ok(self.rx.pop_front())
    }
    fn pace(&mut self, ms: u64) {
        self.clock += ms;
    }
}

fn ack(nonce: i64, version: i64, capabilities: i64) -> Vec<u8> {
    cbor::encode(
        T_BLE_VERSION,
        S_BLE_VERSION_HOST_SESSION,
        &Value::Array(vec![
            Value::I64(version),
            Value::I64(capabilities),
            Value::I64(nonce),
        ]),
    )
}

// ------------------------------------------------------------------ tests

#[test]
fn init_frame_two_carries_host_session_request_byte_exact() {
    let fixture = BusFixture::new("frame2");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    svc.set_host_session_nonce(0x0102_0304);
    let mut link = RawLink::new();

    svc.start(0, &mut bus, &mut link).expect("start");

    let frames = link.payloads(T_BLE_VERSION);
    assert_eq!(frames.len(), 1, "one version frame: {frames:?}");
    // Both inner keys in one frame: the version request and the host-session
    // request `[1, 1, nonce]`. CBOR maps carry no order, so each entry is
    // identified by its absolute key; the whole frame, framing bytes and both
    // CRCs included, is pinned.
    let expected = vec![
        SYNC1, SYNC2, 0x00, // frame id: T_BLE_VERSION as u8
        0x14, 0x00, // payload length, little-endian
        0xFC, 0x49, // header CRC-16/ARC
        0xA1, // map(1)
        0x19, 0xA0, 0x00, // 0xA000
        0xA2, // map(2)
        0x19, 0xA0, 0x02, 0x00, // 0xA002: 0
        0x19, 0xA0, 0x03, 0x83, 0x01, 0x01, 0x1A, 0x01, 0x02, 0x03,
        0x04, // 0xA003: [1,1,nonce]
        0xD2, 0x62, // payload CRC-16/ARC
    ];
    assert_eq!(
        link.raw_frame(T_BLE_VERSION),
        expected.as_slice(),
        "host-session frame bytes"
    );
    assert_eq!(link.raw_frame(T_BLE_VERSION)[2], T_BLE_VERSION as u8);

    let entries = cbor::decode(&frames[0]).expect("decode");
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert_eq!(
        (entries[0].msg_type, entries[0].subtype),
        (T_BLE_VERSION, T_BLE_VERSION + 2)
    );
    assert_eq!(entries[0].value, Value::U64(0));
    assert_eq!(
        (entries[1].msg_type, entries[1].subtype),
        (T_BLE_VERSION, T_BLE_VERSION + S_BLE_VERSION_HOST_SESSION)
    );
    assert_eq!(
        entries[1].value,
        Value::Array(vec![Value::U64(1), Value::U64(1), Value::U64(0x0102_0304)])
    );
}

#[test]
fn host_session_ack_with_matching_nonce_sets_external_temperature_capability() {
    let fixture = BusFixture::new("ack");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    svc.set_host_session_nonce(4242);
    let mut link = RawLink::new();
    svc.start(0, &mut bus, &mut link).expect("start");
    assert_eq!(svc.host_capabilities(), 0);

    // A mismatched nonce and a wrong protocol version are ignored.
    svc.handle_frame(
        0,
        &ack(4243, 1, HOST_CAP_EXTERNAL_TEMPERATURE as i64),
        &mut bus,
        &mut link,
    )
    .unwrap();
    assert_eq!(svc.host_capabilities(), 0, "wrong nonce");
    svc.handle_frame(
        0,
        &ack(4242, 2, HOST_CAP_EXTERNAL_TEMPERATURE as i64),
        &mut bus,
        &mut link,
    )
    .unwrap();
    assert_eq!(svc.host_capabilities(), 0, "wrong version");

    // Only the negotiations that match grant the capability.
    svc.handle_frame(
        0,
        &ack(4242, 1, HOST_CAP_EXTERNAL_TEMPERATURE as i64),
        &mut bus,
        &mut link,
    )
    .unwrap();
    assert_eq!(svc.host_capabilities(), HOST_CAP_EXTERNAL_TEMPERATURE);

    // The timeout is not fatal: all seven init frames still went out.
    let fixture = BusFixture::new("ack-timeout");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    svc.set_host_session_nonce(7);
    let mut link = RawLink::new();
    svc.start(0, &mut bus, &mut link)
        .expect("init continues without an ACK");
    svc.advance_to(1000, &mut bus, &mut link);
    assert!(link.written.len() >= 7, "{:?}", link.written.len());
    // An ACK after the 300 ms window no longer counts.
    svc.handle_frame(
        0,
        &ack(7, 1, HOST_CAP_EXTERNAL_TEMPERATURE as i64),
        &mut bus,
        &mut link,
    )
    .unwrap();
    assert_eq!(svc.host_capabilities(), 0, "late ACK is ignored");
}

#[test]
fn external_temperature_tenths_reach_scooter_temperature() {
    let fixture = BusFixture::new("temp");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    let mut link = RawLink::new();

    let payload = cbor::encode(T_VEHICLE_STATE, S_VEHICLE_TEMPERATURE, &Value::I64(235));
    svc.handle_frame(0, &payload, &mut bus, &mut link).unwrap();

    let scooter = bus.state_get(StateKey::Scooter).unwrap();
    assert_eq!(
        scooter.get("temperature"),
        Some(&Val::Text("23.5".to_string()))
    );
}

#[test]
fn malformed_host_session_ack_is_ignored_without_failing() {
    let fixture = BusFixture::new("ack-malformed");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    svc.set_host_session_nonce(11);
    let mut link = RawLink::new();
    svc.start(0, &mut bus, &mut link).expect("start");

    // Neither a non-CBOR frame nor a wrong value shape reaches the capability
    // state, and none of them fails the dispatch.
    svc.handle_frame(0, &[0xff], &mut bus, &mut link).unwrap();
    let shapes = [
        Value::Text("ack".into()),
        Value::Array(vec![Value::I64(1), Value::I64(1)]),
        Value::Array(vec![Value::Text("1".into()), Value::I64(1), Value::I64(11)]),
        Value::Array(vec![Value::I64(1), Value::I64(1), Value::Text("11".into())]),
    ];
    for value in shapes {
        let payload = cbor::encode(T_BLE_VERSION, S_BLE_VERSION_HOST_SESSION, &value);
        svc.handle_frame(0, &payload, &mut bus, &mut link).unwrap();
        assert_eq!(svc.host_capabilities(), 0, "shape {value:?} must not grant");
    }

    // A malformed ACK does not consume the pending nonce: the next well-formed
    // one still negotiates.
    svc.handle_frame(
        0,
        &ack(11, 1, HOST_CAP_EXTERNAL_TEMPERATURE as i64),
        &mut bus,
        &mut link,
    )
    .unwrap();
    assert_eq!(svc.host_capabilities(), HOST_CAP_EXTERNAL_TEMPERATURE);
}

#[test]
fn overlong_host_session_ack_is_ignored_and_keeps_the_nonce() {
    let fixture = BusFixture::new("ack-overlong");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    svc.set_host_session_nonce(11);
    let mut link = RawLink::new();
    svc.start(0, &mut bus, &mut link).expect("start");

    // `[1, 1, 11, 0]`: a valid three-element prefix followed by an extra
    // element. The nRF's ACK is exactly three elements; a longer array is a
    // different shape and must not negotiate. Without the length guard the
    // prefix alone would grant and consume the nonce.
    let overlong = Value::Array(vec![
        Value::I64(1),
        Value::I64(1),
        Value::I64(11),
        Value::I64(0),
    ]);
    let payload = cbor::encode(T_BLE_VERSION, S_BLE_VERSION_HOST_SESSION, &overlong);
    svc.handle_frame(0, &payload, &mut bus, &mut link).unwrap();
    assert_eq!(svc.host_capabilities(), 0, "overlong shape must not grant");

    // The rejected shape leaves the request pending: the exact three-element
    // ACK still negotiates.
    svc.handle_frame(
        0,
        &ack(11, 1, HOST_CAP_EXTERNAL_TEMPERATURE as i64),
        &mut bus,
        &mut link,
    )
    .unwrap();
    assert_eq!(svc.host_capabilities(), HOST_CAP_EXTERNAL_TEMPERATURE);
}

#[test]
fn ack_without_a_pending_nonce_is_ignored() {
    let fixture = BusFixture::new("ack-no-pending");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    let mut link = RawLink::new();

    svc.handle_frame(
        0,
        &ack(1, 1, HOST_CAP_EXTERNAL_TEMPERATURE as i64),
        &mut bus,
        &mut link,
    )
    .unwrap();
    assert_eq!(svc.host_capabilities(), 0, "no request was pending");
}

#[test]
fn capabilities_outside_bit_zero_are_rejected() {
    let fixture = BusFixture::new("ack-caps");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    svc.set_host_session_nonce(99);
    let mut link = RawLink::new();
    svc.start(0, &mut bus, &mut link).expect("start");

    for caps in [-1i64, 2, 3] {
        svc.handle_frame(0, &ack(99, 1, caps), &mut bus, &mut link)
            .unwrap();
        assert_eq!(svc.host_capabilities(), 0, "caps {caps} must be rejected");
    }
    // The rejection leaves the request pending, so the granted subset lands.
    svc.handle_frame(0, &ack(99, 1, 1), &mut bus, &mut link)
        .unwrap();
    assert_eq!(svc.host_capabilities(), HOST_CAP_EXTERNAL_TEMPERATURE);
}

#[test]
fn late_host_session_ack_is_ignored_and_non_fatal() {
    let fixture = BusFixture::new("ack-late");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    svc.set_host_session_nonce(7);
    let mut link = RawLink::new();
    svc.start(0, &mut bus, &mut link)
        .expect("start runs to completion");

    let deadline = 50 + HOST_SESSION_ACK_TIMEOUT_MS; // request written after frame 1
    svc.advance_to(deadline + 1, &mut bus, &mut link);
    svc.handle_frame(
        0,
        &ack(7, 1, HOST_CAP_EXTERNAL_TEMPERATURE as i64),
        &mut bus,
        &mut link,
    )
    .expect("a late ACK is not an error");
    assert_eq!(svc.host_capabilities(), 0, "past the 300 ms window");
    // The expiry consumed the pending nonce: a replay is ignored as well.
    svc.handle_frame(
        0,
        &ack(7, 1, HOST_CAP_EXTERNAL_TEMPERATURE as i64),
        &mut bus,
        &mut link,
    )
    .unwrap();
    assert_eq!(svc.host_capabilities(), 0, "expired request stays expired");
}

#[test]
fn init_does_not_wait_for_the_ack() {
    let fixture = BusFixture::new("non-blocking");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    svc.set_host_session_nonce(5);
    let mut link = RawLink::new();

    // No ACK is queued. If the init sequence polled the link the read counter
    // would move; if it waited it would advance the virtual clock.
    svc.start(0, &mut bus, &mut link).expect("start");
    assert_eq!(link.reads, 0, "init must not read the link");
    assert_eq!(svc.now_ms(), 300, "init must not wait for the ACK");
    assert_eq!(link.written.len(), 7, "all init frames still went out");
}

#[test]
fn nonce_fallback_maps_the_clock_into_the_positive_range() {
    // Entropy wins when it yields a nonzero 31-bit value.
    assert_eq!(host_session_nonce_from(Some([1, 2, 3, 4]), 9), 0x0403_0201);
    // All-zero entropy falls through to the clock fallback.
    assert_eq!(host_session_nonce_from(Some([0; 4]), 9), 10);
    assert_eq!(host_session_nonce_from(None, 0), 1);
    assert_eq!(host_session_nonce_from(None, 12_345), 12_346);
    let max = host_session_nonce_from(None, u128::MAX);
    assert!(max > 0 && max <= 0x7fff_fffe, "nonce {max} out of range");
}

#[test]
fn drawn_nonce_is_positive_and_its_ack_is_accepted() {
    let fixture = BusFixture::new("nonce-draw");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    let mut link = RawLink::new();
    svc.start(0, &mut bus, &mut link).expect("start");

    let payload = link.payloads(T_BLE_VERSION).remove(0);
    let entries = cbor::decode(&payload).expect("decode");
    let Value::Array(items) = &entries[1].value else {
        panic!("host-session value is not an array: {:?}", entries[1].value);
    };
    let nonce = items[2].as_i64().expect("nonce") as i32;
    assert!(nonce > 0, "drawn nonce {nonce} must be positive");

    svc.handle_frame(
        0,
        &ack(nonce as i64, 1, HOST_CAP_EXTERNAL_TEMPERATURE as i64),
        &mut bus,
        &mut link,
    )
    .unwrap();
    assert_eq!(svc.host_capabilities(), HOST_CAP_EXTERNAL_TEMPERATURE);
}

#[test]
fn unrelated_or_non_integer_vehicle_values_are_ignored() {
    let fixture = BusFixture::new("vehicle-shapes");
    let mut bus = fixture.client;
    let mut svc = Service::new(Config::default());
    let mut link = RawLink::new();

    // Another vehicle subtype, then the temperature subtype with a non-integer
    // payload: neither writes `scooter.temperature`.
    for value in [
        (S_VEHICLE_STATE, Value::I64(235)),
        (S_VEHICLE_TEMPERATURE, Value::Text("23.5".into())),
    ] {
        let payload = cbor::encode(T_VEHICLE_STATE, value.0, &value.1);
        svc.handle_frame(0, &payload, &mut bus, &mut link).unwrap();
    }
    let temperature = bus
        .state_get(StateKey::Scooter)
        .ok()
        .and_then(|h| h.get("temperature").cloned());
    assert_eq!(temperature, None);
}
