//! Range-session identity and refusal codes on the OTA tunnel framing. The
//! receiver is driven directly through the [`bulk::Ota`] adapter; its host
//! effects are recorded.

mod support;

use std::path::PathBuf;

use scootie_bluetooth::ble_cbor::Value;
use scootie_bluetooth::bulk::Ota;
use scootie_bluetooth::consts::*;
use scootie_bluetooth::ota;
use scootie_bluetooth::ota::types as otap;

#[derive(Default)]
struct RecordingHost {
    statuses: Vec<Vec<u8>>,
    notified: Vec<String>,
    notified_components: Vec<(otap::Component, String)>,
    cleared: u32,
    published: u32,
    published_components: Vec<(otap::Component, bool)>,
    range_chunks: Vec<(otap::Component, u64, Vec<u8>)>,
    stats: (u64, u64),
    expected: Option<String>,
}

impl ota::Host for RecordingHost {
    fn send_status(&mut self, payload: &[u8]) {
        self.statuses.push(payload.to_vec());
    }
    fn set_inhibitor(&mut self) {}
    fn clear_inhibitor(&mut self) {}
    fn installed_version(&mut self, _component: otap::Component) -> String {
        String::new()
    }
    fn supports_component(&mut self, _component: otap::Component) -> bool {
        true
    }
    fn install(
        &mut self,
        _component: otap::Component,
        _path: &std::path::Path,
    ) -> Result<(), String> {
        Ok(())
    }
    fn install_error(&mut self, _component: otap::Component) -> Option<String> {
        None
    }
    fn publish_status(&mut self, _status: &ota::Status) {}
    fn expected_update_version(&mut self, _component: otap::Component) -> Option<String> {
        self.expected.clone()
    }
    fn publish_range_session(
        &mut self,
        component: otap::Component,
        session: Option<&otap::RangeOpen>,
    ) {
        self.published += 1;
        self.published_components
            .push((component, session.is_some()));
    }
    fn range_stats(&mut self, _component: otap::Component) -> (u64, u64) {
        self.stats
    }
    fn notify_range(&mut self, component: otap::Component, request: &str) {
        self.notified.push(request.to_string());
        self.notified_components
            .push((component, request.to_string()));
    }
    fn range_data(&mut self, component: otap::Component, offset: u64, data: &[u8]) {
        self.range_chunks.push((component, offset, data.to_vec()));
    }
    fn clear_range_capability(&mut self) {
        self.cleared += 1;
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "scootie-range-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn sha() -> Vec<u8> {
    vec![9u8; 32]
}

fn open_payload(tag: &str) -> Value {
    scootie_bluetooth::ble_cbor::map([
        ("tag", Value::Text(tag.into())),
        ("size", Value::U64(1 << 20)),
        ("sha256", Value::Bytes(sha())),
    ])
}

#[test]
fn range_open_notifies_update_service_and_reports_a_session() {
    let mut ota = Ota::new(temp_dir("open"));
    let mut host = RecordingHost::default();
    let response = ota
        .range_open(&open_payload("release-1"), 0, &mut host)
        .expect("range open");
    let session = response.u64_field("session").expect("session id");
    assert!(session >= 1);
    assert!(
        host.notified
            .iter()
            .any(|r| r.starts_with("range-session:open")),
        "notified: {:?}",
        host.notified
    );
    assert!(host.published >= 1, "the capability fields were published");
    assert!(
        host.statuses
            .iter()
            .any(|s| s.first() == Some(&otap::OP_RANGE_OPEN_ACK)),
        "a RANGE_OPEN_ACK was produced"
    );
}

#[test]
fn range_req_and_end_are_session_and_length_checked() {
    let mut ota = Ota::new(temp_dir("req"));
    let mut host = RecordingHost::default();
    let session = ota
        .range_open(&open_payload("release-2"), 0, &mut host)
        .unwrap()
        .u64_field("session")
        .unwrap();

    // A request naming another session is refused.
    let wrong = scootie_bluetooth::ble_cbor::map([
        ("session", Value::U64(session + 1)),
        ("offset", Value::U64(0)),
        ("length", Value::U64(4096)),
    ]);
    assert_eq!(ota.range_req(&wrong, 0, &mut host), Err(E_SESSION));

    // Length bounds are enforced before the receiver sees the request.
    for length in [0u64, u64::from(otap::MAX_RANGE_LEN) + 1] {
        let bad = scootie_bluetooth::ble_cbor::map([
            ("session", Value::U64(session)),
            ("offset", Value::U64(0)),
            ("length", Value::U64(length)),
        ]);
        assert_eq!(
            ota.range_req(&bad, 0, &mut host),
            Err(E_INVALID),
            "length {length}"
        );
    }

    // A valid request is forwarded to update-service.
    let good = scootie_bluetooth::ble_cbor::map([
        ("session", Value::U64(session)),
        ("offset", Value::U64(1024)),
        ("length", Value::U64(4096)),
    ]);
    ota.range_req(&good, 0, &mut host).unwrap();
    assert!(
        host.notified.iter().any(|r| r.starts_with("range-req")),
        "notified: {:?}",
        host.notified
    );

    // RANGE_END clears the published capability.
    let end = scootie_bluetooth::ble_cbor::map([("session", Value::U64(session))]);
    ota.range_end(&end, 0, &mut host).unwrap();
    assert!(
        host.published >= 2,
        "the range capability is cleared per component"
    );
    assert!(
        host.notified
            .iter()
            .any(|r| r.starts_with("range-session:end")),
        "notified: {:?}",
        host.notified
    );
}

#[test]
fn a_new_receiver_clears_the_published_capability() {
    let mut ota = Ota::new(temp_dir("clear"));
    let mut host = RecordingHost::default();
    ota.receiver.disconnect(&mut host);
    assert_eq!(host.cleared, 1, "cleared without a session");
}

#[test]
fn range_open_parses_optional_component_for_mdb_and_dbc() {
    let mut ota = Ota::new(temp_dir("dbc-open"));
    let mut host = RecordingHost::default();

    // Invalid component rejected before opening a session.
    let bad = scootie_bluetooth::ble_cbor::map([
        ("component", Value::Text("nrf".into())),
        ("tag", Value::Text("release-dbc".into())),
        ("size", Value::U64(1 << 20)),
        ("sha256", Value::Bytes(sha())),
    ]);
    assert_eq!(ota.range_open(&bad, 0, &mut host), Err(E_INVALID));
    assert!(ota.receiver.range_session().is_none());

    // Explicit "dbc" opens a DBC range session.
    let dbc = scootie_bluetooth::ble_cbor::map([
        ("component", Value::Text("dbc".into())),
        ("tag", Value::Text("release-dbc".into())),
        ("size", Value::U64(1 << 20)),
        ("sha256", Value::Bytes(sha())),
    ]);
    let resp = ota.range_open(&dbc, 0, &mut host).expect("dbc range open");
    assert!(resp.u64_field("session").unwrap() >= 1);
    assert_eq!(
        ota.receiver.range_session().map(|s| s.component),
        Some(otap::Component::Dbc)
    );
    assert_eq!(
        host.published_components.last(),
        Some(&(otap::Component::Dbc, true))
    );
}

#[test]
fn range_session_survives_swu_handoff_and_delivers_range_chunks() {
    use scootie_bluetooth::bulk::encode_data_frame;
    use sha2::{Digest, Sha256};

    let mut ota = Ota::new(temp_dir("survive-complete"));
    let mut host = RecordingHost {
        stats: (12_345, 98_765),
        ..RecordingHost::default()
    };

    // 1. Open phone range session for MDB.
    let range_sess = ota
        .range_open(&open_payload("release-delta"), 0, &mut host)
        .unwrap()
        .u32_field("session")
        .unwrap();
    assert!(ota.receiver.range_session().is_some());

    // 2. Upload `.swu` bundle for the same component and complete it.
    let swu = b"fake-delta-swu-payload";
    let swu_sha: [u8; 32] = Sha256::digest(swu).into();
    let start_resp = ota
        .start(
            &scootie_bluetooth::ble_cbor::map([
                ("component", Value::Text("mdb".into())),
                ("bundle_id", Value::Text("scootie-mdb-delta.swu".into())),
                ("size", Value::U64(swu.len() as u64)),
                ("sha256", Value::Bytes(swu_sha.to_vec())),
            ]),
            10,
            &mut host,
        )
        .expect("start while range session open");
    let swu_sess = start_resp.u32_field("session").unwrap();
    assert_ne!(swu_sess, range_sess);

    let swu_frame = encode_data_frame(swu_sess, 0, swu);
    ota.on_data(&swu_frame, 20, &mut host).unwrap();
    let complete = ota
        .complete(
            &scootie_bluetooth::ble_cbor::map([("session", Value::U64(u64::from(swu_sess)))]),
            30,
            &mut host,
        )
        .unwrap();
    assert_eq!(complete.text_field("status"), Some("installing"));

    // Range session MUST stay open across handle_complete so scootie-update can pull deltas.
    assert!(
        ota.receiver.range_session().is_some(),
        "handle_complete must not clear the open range session"
    );
    assert!(
        !host.notified.iter().any(|r| r == "range-session:end"),
        "must not emit range-session:end during .swu handoff: {:?}",
        host.notified
    );

    // 3. Register an outbound range request (from scootie-update) and feed CH_OTA bytes.
    assert!(ota.receiver.enqueue_range_req(otap::RangeReq {
        offset: 4096,
        len: 8
    }));
    let range_frame = encode_data_frame(range_sess, 4096, b"deltadat");
    ota.on_data(&range_frame, 40, &mut host).unwrap();
    assert_eq!(
        host.range_chunks,
        vec![(otap::Component::Mdb, 4096, b"deltadat".to_vec())]
    );

    // 4. Closing the range session reports real (fetched, reused) stats and clears it.
    let end_resp = ota
        .range_end(
            &scootie_bluetooth::ble_cbor::map([("session", Value::U64(u64::from(range_sess)))]),
            50,
            &mut host,
        )
        .unwrap();
    assert_eq!(end_resp.u64_field("fetched"), Some(12_345));
    assert_eq!(end_resp.u64_field("reused"), Some(98_765));
    assert!(ota.receiver.range_session().is_none());
}

#[test]
fn enqueue_range_req_validates_bounds_and_caps_in_flight() {
    use scootie_bluetooth::bulk::encode_data_frame;

    let mut ota = Ota::new(temp_dir("bounds"));
    let mut host = RecordingHost::default();
    let open = scootie_bluetooth::ble_cbor::map([
        ("tag", Value::Text("release-bounds".into())),
        ("size", Value::U64(16_384)),
        ("sha256", Value::Bytes(sha())),
    ]);
    let sess = ota
        .range_open(&open, 0, &mut host)
        .unwrap()
        .u32_field("session")
        .unwrap();

    // Zero length, > MAX_RANGE_LEN, and past-end requests are rejected.
    assert!(!ota
        .receiver
        .enqueue_range_req(otap::RangeReq { offset: 0, len: 0 }));
    assert!(!ota.receiver.enqueue_range_req(otap::RangeReq {
        offset: 0,
        len: otap::MAX_RANGE_LEN + 1,
    }));
    assert!(!ota.receiver.enqueue_range_req(otap::RangeReq {
        offset: 16_000,
        len: 1024
    }));
    assert_eq!(
        ota.receiver.range_slots_available(),
        usize::from(otap::MAX_RANGES_IN_FLIGHT)
    );

    // Fill up to MAX_RANGES_IN_FLIGHT (4); 5th is refused until one finishes.
    for i in 0..u64::from(otap::MAX_RANGES_IN_FLIGHT) {
        assert!(ota.receiver.enqueue_range_req(otap::RangeReq {
            offset: i * 1024,
            len: 4,
        }));
    }
    assert_eq!(ota.receiver.range_slots_available(), 0);
    assert!(!ota.receiver.enqueue_range_req(otap::RangeReq {
        offset: 8192,
        len: 4
    }));

    // Completing the first feed frees one slot.
    let frame = encode_data_frame(sess, 0, b"abcd");
    ota.on_data(&frame, 10, &mut host).unwrap();
    assert_eq!(ota.receiver.range_slots_available(), 1);
    assert!(ota.receiver.enqueue_range_req(otap::RangeReq {
        offset: 8192,
        len: 4
    }));
}

fn map_open_payload(tag: &str, sha_bytes: &[u8]) -> Value {
    scootie_bluetooth::ble_cbor::map([
        ("component", Value::Text("map".into())),
        ("tag", Value::Text(tag.into())),
        ("size", Value::U64(1 << 20)),
        ("sha256", Value::Bytes(sha_bytes.to_vec())),
    ])
}

#[test]
fn map_range_open_accepts_arbitrary_tag_without_firmware_update_plan() {
    let mut ota = Ota::new(temp_dir("map-open"));
    let mut host = RecordingHost {
        expected: Some("firmware-v9".into()),
        ..RecordingHost::default()
    };

    // The firmware target check still applies to MDB, but never to a map.
    assert_eq!(
        ota.range_open(&open_payload("other-tag"), 0, &mut host),
        Err(E_INVALID)
    );
    assert!(ota.receiver.range_session().is_none());

    // Tag and digest validation is unchanged for map opens.
    assert_eq!(
        ota.range_open(&map_open_payload("map-2026-03", &[9u8; 31]), 0, &mut host),
        Err(E_INVALID)
    );
    assert_eq!(
        ota.range_open(&map_open_payload("", &sha()), 0, &mut host),
        Err(E_INVALID)
    );

    let response = ota
        .range_open(&map_open_payload("map-2026-03", &sha()), 0, &mut host)
        .expect("map range open");
    let session = response.u32_field("session").expect("session id");
    assert!(session >= 1);
    assert_eq!(
        ota.receiver.range_session().map(|s| s.component),
        Some(otap::Component::Map)
    );
    assert_eq!(
        host.published_components.last(),
        Some(&(otap::Component::Map, true))
    );
    assert!(host
        .notified_components
        .iter()
        .any(|(component, request)| *component == otap::Component::Map
            && request == "range-session:open:map-2026-03"));
}

#[test]
fn map_range_req_data_stats_and_end_route_through_the_map_component() {
    use scootie_bluetooth::bulk::encode_data_frame;

    let mut ota = Ota::new(temp_dir("map-flow"));
    let mut host = RecordingHost {
        stats: (4096, 8192),
        ..RecordingHost::default()
    };
    let session = ota
        .range_open(&map_open_payload("map-2026-03", &sha()), 0, &mut host)
        .unwrap()
        .u32_field("session")
        .unwrap();

    let req = scootie_bluetooth::ble_cbor::map([
        ("session", Value::U64(u64::from(session))),
        ("offset", Value::U64(1024)),
        ("length", Value::U64(8)),
    ]);
    ota.range_req(&req, 0, &mut host).unwrap();
    assert_eq!(
        host.notified_components.last(),
        Some(&(otap::Component::Map, "range-req:1024:8".to_string()))
    );

    let frame = encode_data_frame(session, 1024, b"mapchunk");
    ota.on_data(&frame, 10, &mut host).unwrap();
    assert_eq!(
        host.range_chunks,
        vec![(otap::Component::Map, 1024, b"mapchunk".to_vec())]
    );

    let end = ota
        .range_end(
            &scootie_bluetooth::ble_cbor::map([("session", Value::U64(u64::from(session)))]),
            20,
            &mut host,
        )
        .unwrap();
    assert_eq!(end.u64_field("fetched"), Some(4096));
    assert_eq!(end.u64_field("reused"), Some(8192));
    assert_eq!(
        host.published_components.last(),
        Some(&(otap::Component::Map, false))
    );
    assert!(host
        .notified_components
        .iter()
        .any(|(component, request)| *component == otap::Component::Map
            && request == "range-session:end"));
    assert!(ota.receiver.range_session().is_none());
}

#[test]
fn map_range_disconnect_clears_session_and_notifies_mapstore() {
    let mut ota = Ota::new(temp_dir("map-disconnect"));
    let mut host = RecordingHost::default();
    ota.range_open(&map_open_payload("map-2026-03", &sha()), 0, &mut host)
        .unwrap();
    ota.receiver.disconnect(&mut host);
    assert!(ota.receiver.range_session().is_none());
    assert_eq!(
        host.published_components.last(),
        Some(&(otap::Component::Map, false))
    );
    assert!(host
        .notified_components
        .iter()
        .any(|(component, request)| *component == otap::Component::Map
            && request == "range-session:end"));
}

#[test]
fn map_start_is_rejected_because_maps_use_range_sessions() {
    let mut ota = Ota::new(temp_dir("map-start"));
    let mut host = RecordingHost::default();
    let start = scootie_bluetooth::ble_cbor::map([
        ("component", Value::Text("map".into())),
        ("bundle_id", Value::Text("map-bundle".into())),
        ("size", Value::U64(1)),
        ("sha256", Value::Bytes(sha())),
    ]);
    assert_eq!(ota.start(&start, 0, &mut host), Err(E_INVALID));
    assert!(!ota.busy());
}

#[test]
fn range_open_succeeds_after_dbc_pending_reboot_and_still_rejects_active_install() {
    use scootie_bluetooth::bulk::encode_data_frame;
    use sha2::{Digest, Sha256};

    let mut ota = Ota::new(temp_dir("dbc-then-mdb"));
    let mut host = RecordingHost::default();

    // 1. Complete a DBC bundle install so the receiver enters State::Installing.
    let dbc_swu = b"fake-dbc-swu-payload";
    let dbc_sha: [u8; 32] = Sha256::digest(dbc_swu).into();
    let dbc_sess = ota
        .start(
            &scootie_bluetooth::ble_cbor::map([
                ("component", Value::Text("dbc".into())),
                ("bundle_id", Value::Text("scootie-dbc-v2.swu".into())),
                ("size", Value::U64(dbc_swu.len() as u64)),
                ("sha256", Value::Bytes(dbc_sha.to_vec())),
            ]),
            10,
            &mut host,
        )
        .expect("dbc start")
        .u32_field("session")
        .unwrap();
    let dbc_frame = encode_data_frame(dbc_sess, 0, dbc_swu);
    ota.on_data(&dbc_frame, 20, &mut host).unwrap();
    ota.complete(
        &scootie_bluetooth::ble_cbor::map([("session", Value::U64(u64::from(dbc_sess)))]),
        30,
        &mut host,
    )
    .expect("dbc complete");
    assert_eq!(ota.receiver.state(), ota::State::Installing);

    // While DBC is actively installing, opening an MDB range session must still fail.
    let mdb_open = scootie_bluetooth::ble_cbor::map([
        ("component", Value::Text("mdb".into())),
        ("tag", Value::Text("release-mdb-v2".into())),
        ("size", Value::U64(1 << 20)),
        ("sha256", Value::Bytes(sha())),
    ]);
    assert_eq!(ota.range_open(&mdb_open, 40, &mut host), Err(E_UNAVAILABLE));

    // 2. DBC finishes with pending-reboot ("applies on next power-on"), leaving
    //    state = Idle and waiting_outcome = true.
    ota.receiver
        .on_install_field(50, "dbc", "status:dbc", "pending-reboot", &mut host);
    assert_eq!(ota.receiver.state(), ota::State::Idle);
    assert!(ota.receiver.waiting_outcome());
    assert_eq!(ota.receiver.last_phase(), otap::PHASE_PENDING_REBOOT);

    // 3. Step 2 (MDB) opens a delta range session immediately without rebooting DBC first.
    let resp = ota
        .range_open(&mdb_open, 60, &mut host)
        .expect("mdb range_open after dbc pending-reboot");
    assert!(resp.u64_field("session").unwrap() >= 1);
    assert!(!ota.receiver.waiting_outcome());
    assert_eq!(ota.receiver.last_phase(), otap::PHASE_IDLE);
    assert_eq!(
        ota.receiver.range_session().map(|s| s.component),
        Some(otap::Component::Mdb)
    );
}
