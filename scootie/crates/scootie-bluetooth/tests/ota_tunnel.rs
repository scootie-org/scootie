//! The OTA route over the mux: CBOR
//! `ota.*` on CTRL, data on the OTA channel, the existing receiver behind it.

mod support;

use sha2::{Digest, Sha256};
use support::*;

use scootie_bluetooth::bulk;
use scootie_bluetooth::consts::*;

fn sha(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn hello_owner(
    svc: &mut scootie_bluetooth::Service,
    bus: &mut scootie_bus::client::Client,
    link: &mut WireLink,
) {
    link_event(svc, bus, link, &connected(247));
    link_event(svc, bus, link, &sec_changed(1, 3, 1));
    link_event(svc, bus, link, &tx_ready(PATH_OWNER, 247));
    let response = rpc(
        svc,
        bus,
        link,
        PATH_OWNER,
        M_SESSION_HELLO,
        1,
        scootie_bluetooth::ble_cbor::map([
            ("ver", scootie_bluetooth::ble_cbor::Value::U64(1)),
            (
                "app",
                scootie_bluetooth::ble_cbor::Value::Text("test".into()),
            ),
            (
                "appver",
                scootie_bluetooth::ble_cbor::Value::Text("1".into()),
            ),
            (
                "features",
                scootie_bluetooth::ble_cbor::Value::Array(vec![]),
            ),
        ]),
    );
    assert_eq!(response.bool_field("o"), Some(true), "hello: {response:?}");
    assert_eq!(
        response.get("p").and_then(|p| p.text_field("role")),
        Some("owner")
    );
}

#[test]
fn owner_hello_over_the_tunnel_grants_every_scope() {
    let (mut bus, mut svc, mut link) = start_service("ota-hello-owner");
    hello_owner(&mut svc, &mut bus.client, &mut link);
    assert_eq!(svc.session().scopes, SCOPE_ALL);
    let response = ctrl_responses(&link);
    let hello = response.last().expect("a hello response");
    let p = hello.get("p").unwrap();
    assert_eq!(p.u64_field("scopes"), Some(SCOPE_ALL as u64));
    assert_eq!(p.u64_field("mtu"), Some(247));
    assert_eq!(p.u64_field("max_fragment"), Some(244));
    assert!(p.get("challenge").is_none(), "owner path has no challenge");
}

#[test]
fn share_hello_carries_a_fresh_challenge() {
    let (mut bus, mut svc, mut link) = start_service("ota-hello-share");
    link_event(&mut svc, &mut bus.client, &mut link, &connected(247));
    link_event(
        &mut svc,
        &mut bus.client,
        &mut link,
        &tx_ready(PATH_SHARE, 247),
    );
    let response = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_SESSION_HELLO,
        1,
        scootie_bluetooth::ble_cbor::map([("ver", scootie_bluetooth::ble_cbor::Value::U64(1))]),
    );
    assert_eq!(response.bool_field("o"), Some(true), "{response:?}");
    let p = response.get("p").unwrap();
    assert_eq!(p.text_field("role"), Some("anonymous"));
    assert_eq!(p.u64_field("scopes"), Some(0));
    let challenge = p.bytes_field("challenge").expect("share challenge");
    assert_eq!(challenge.len(), 32);
}

#[test]
fn ota_start_streams_over_the_ota_channel_and_queues_the_install() {
    let (mut bus, mut svc, mut link) = start_service("ota-start");
    hello_owner(&mut svc, &mut bus.client, &mut link);
    let data: Vec<u8> = (0..600u32).map(|i| (i * 7) as u8).collect();
    let start = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_OTA_START,
        2,
        scootie_bluetooth::ble_cbor::map([
            (
                "component",
                scootie_bluetooth::ble_cbor::Value::Text("mdb".into()),
            ),
            (
                "bundle_id",
                scootie_bluetooth::ble_cbor::Value::Text("mdb-bundle".into()),
            ),
            (
                "size",
                scootie_bluetooth::ble_cbor::Value::U64(data.len() as u64),
            ),
            (
                "sha256",
                scootie_bluetooth::ble_cbor::Value::Bytes(sha(&data).to_vec()),
            ),
        ]),
    );
    assert_eq!(start.bool_field("o"), Some(true), "start: {start:?}");
    let p = start.get("p").unwrap();
    let session = p.u32_field("session").expect("session id");
    let chunk = p.u16_field("chunk").unwrap() as usize;
    assert!(chunk > 0 && chunk <= 240);

    for (index, part) in data.chunks(chunk).enumerate() {
        let offset = index * chunk;
        let frame = bulk::encode_data_frame(session, offset as u64, part);
        let _ = index;
        send_message(
            &mut svc,
            &mut bus.client,
            &mut link,
            PATH_OWNER,
            CH_OTA,
            &frame,
        );
    }
    let complete = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_OTA_COMPLETE,
        3,
        scootie_bluetooth::ble_cbor::map([(
            "session",
            scootie_bluetooth::ble_cbor::Value::U64(session as u64),
        )]),
    );
    assert_eq!(
        complete.bool_field("o"),
        Some(true),
        "complete: {complete:?}\nall: {:#?}",
        ctrl_responses(&link)
    );

    // The receiver hands the staged file to update-service.
    let queued = bus
        .client
        .queue_receive("scooter:update:mdb", 500)
        .unwrap()
        .expect("an install request");
    let text = String::from_utf8(queued).unwrap();
    assert!(text.starts_with("update-from-file:"), "{text}");
}

#[test]
fn ota_start_refuses_bad_components_and_oversized_images() {
    let (mut bus, mut svc, mut link) = start_service("ota-refuse");
    hello_owner(&mut svc, &mut bus.client, &mut link);
    let bad = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_OTA_START,
        9,
        scootie_bluetooth::ble_cbor::map([
            (
                "component",
                scootie_bluetooth::ble_cbor::Value::Text("cpu".into()),
            ),
            (
                "bundle_id",
                scootie_bluetooth::ble_cbor::Value::Text("x".into()),
            ),
            ("size", scootie_bluetooth::ble_cbor::Value::U64(1)),
            (
                "sha256",
                scootie_bluetooth::ble_cbor::Value::Bytes(vec![0; 32]),
            ),
        ]),
    );
    assert_eq!(bad.u64_field("e"), Some(E_INVALID as u64));

    let huge = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_OTA_START,
        10,
        scootie_bluetooth::ble_cbor::map([
            (
                "component",
                scootie_bluetooth::ble_cbor::Value::Text("mdb".into()),
            ),
            (
                "bundle_id",
                scootie_bluetooth::ble_cbor::Value::Text("x".into()),
            ),
            (
                "size",
                scootie_bluetooth::ble_cbor::Value::U64(u32::MAX as u64 + 1),
            ),
            (
                "sha256",
                scootie_bluetooth::ble_cbor::Value::Bytes(vec![0; 32]),
            ),
        ]),
    );
    assert_eq!(
        huge.u64_field("e"),
        Some(E_INVALID as u64),
        "a >4 GiB image"
    );
}

#[test]
fn dbc_start_is_accepted_and_status_is_a_view_method() {
    let (mut bus, mut svc, mut link) = start_service("ota-dbc");
    hello_owner(&mut svc, &mut bus.client, &mut link);
    let data = b"dbc-bundle";
    let start = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_OTA_START,
        4,
        scootie_bluetooth::ble_cbor::map([
            (
                "component",
                scootie_bluetooth::ble_cbor::Value::Text("dbc".into()),
            ),
            (
                "bundle_id",
                scootie_bluetooth::ble_cbor::Value::Text("dbc-1".into()),
            ),
            (
                "size",
                scootie_bluetooth::ble_cbor::Value::U64(data.len() as u64),
            ),
            (
                "sha256",
                scootie_bluetooth::ble_cbor::Value::Bytes(sha(data).to_vec()),
            ),
        ]),
    );
    assert_eq!(start.bool_field("o"), Some(true), "dbc start: {start:?}");
    let status = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_OTA_STATUS,
        5,
        scootie_bluetooth::ble_cbor::map([]),
    );
    assert_eq!(status.bool_field("o"), Some(true));
    let phase = status.get("p").and_then(|p| p.text_field("phase"));
    assert!(
        matches!(phase, Some("transfer") | Some("idle")),
        "{phase:?}"
    );
}

#[test]
fn ota_methods_require_the_manage_scope() {
    let (mut bus, mut svc, mut link) = start_service("ota-scope");
    // Share session: anonymous, VIEW only.
    link_event(&mut svc, &mut bus.client, &mut link, &connected(247));
    link_event(
        &mut svc,
        &mut bus.client,
        &mut link,
        &tx_ready(PATH_SHARE, 247),
    );
    rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_SESSION_HELLO,
        1,
        scootie_bluetooth::ble_cbor::map([("ver", scootie_bluetooth::ble_cbor::Value::U64(1))]),
    );
    let denied = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_OTA_START,
        2,
        scootie_bluetooth::ble_cbor::map([]),
    );
    assert_eq!(denied.u64_field("e"), Some(E_DENIED as u64));
}

#[test]
fn ota_range_queue_emits_ctrl_events_routes_chunks_and_reports_real_stats() {
    use scootie_bus::broker::Val;
    use scootie_bus::state_keys_capnp::StateKey;

    let (mut bus, mut svc, mut link) = start_service("ota-range-e2e");
    hello_owner(&mut svc, &mut bus.client, &mut link);

    // 1. Open range session for MDB (default component).
    let open = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_OTA_RANGE_OPEN,
        2,
        scootie_bluetooth::ble_cbor::map([
            (
                "tag",
                scootie_bluetooth::ble_cbor::Value::Text("v2.0.0".into()),
            ),
            ("size", scootie_bluetooth::ble_cbor::Value::U64(1 << 20)),
            (
                "sha256",
                scootie_bluetooth::ble_cbor::Value::Bytes(vec![0xAB; 32]),
            ),
        ]),
    );
    assert_eq!(open.bool_field("o"), Some(true), "range_open: {open:?}");
    let range_sess = open
        .get("p")
        .and_then(|p| p.u32_field("session"))
        .expect("range session id");
    let ota_hash = bus.client.state_get(StateKey::Ota).unwrap();
    assert_eq!(
        ota_hash.get("range-session:mdb"),
        Some(&Val::Text("open".into()))
    );
    assert_eq!(
        ota_hash.get("range-tag:mdb"),
        Some(&Val::Text("v2.0.0".into()))
    );

    // 2. Upload `.swu` and complete it; range session MUST remain open on the bus.
    let swu = b"delta-swu-manifest-bytes";
    let start = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_OTA_START,
        3,
        scootie_bluetooth::ble_cbor::map([
            (
                "component",
                scootie_bluetooth::ble_cbor::Value::Text("mdb".into()),
            ),
            (
                "bundle_id",
                scootie_bluetooth::ble_cbor::Value::Text("scootie-mdb-v2.0.0.swu".into()),
            ),
            (
                "size",
                scootie_bluetooth::ble_cbor::Value::U64(swu.len() as u64),
            ),
            (
                "sha256",
                scootie_bluetooth::ble_cbor::Value::Bytes(sha(swu).to_vec()),
            ),
        ]),
    );
    assert_eq!(start.bool_field("o"), Some(true), "start: {start:?}");
    let swu_sess = start.get("p").and_then(|p| p.u32_field("session")).unwrap();
    let swu_frame = bulk::encode_data_frame(swu_sess, 0, swu);
    send_message(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        CH_OTA,
        &swu_frame,
    );
    let complete = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_OTA_COMPLETE,
        4,
        scootie_bluetooth::ble_cbor::map([(
            "session",
            scootie_bluetooth::ble_cbor::Value::U64(u64::from(swu_sess)),
        )]),
    );
    assert_eq!(
        complete.bool_field("o"),
        Some(true),
        "complete: {complete:?}"
    );
    let ota_hash = bus.client.state_get(StateKey::Ota).unwrap();
    assert_eq!(
        ota_hash.get("range-session:mdb"),
        Some(&Val::Text("open".into())),
        "range session must remain open after .swu complete"
    );

    // 3. scootie-update queues 5 range requests on `scooter:ota:mdb:req` (cap is 4).
    for i in 0u64..5 {
        let req = format!("range-req:{}:16", (i + 1) * 4096);
        bus.client
            .queue_send("scooter:ota:mdb:req", req.as_bytes())
            .unwrap();
    }
    svc.advance_to(100, &mut bus.client, &mut link);
    for _ in 0..4 {
        peer_ack(&mut svc, &mut bus.client, &mut link);
        svc.pump(&mut bus.client, &mut link).unwrap();
    }

    let range_reqs = |link: &WireLink| -> Vec<(u64, u64)> {
        ctrl_responses(link)
            .into_iter()
            .filter(|v| v.text_field("ev") == Some("ota.range_req"))
            .filter_map(|v| {
                let p = v.get("p")?;
                Some((p.u64_field("offset")?, p.u64_field("len")?))
            })
            .collect()
    };
    assert_eq!(
        range_reqs(&link),
        vec![(4096, 16), (8192, 16), (12288, 16), (16384, 16)],
        "first 4 requests emitted as outbound ota.range_req CTRL events; 5th stays queued"
    );

    // 4. Phone answers the first request over CH_OTA; bytes land on `scooter:ota:mdb:range`
    //    and the freed slot lets the 5th request dequeue on the next tick.
    let chunk = b"0123456789abcdef";
    let data_frame = bulk::encode_data_frame(range_sess, 4096, chunk);
    send_message(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        CH_OTA,
        &data_frame,
    );
    let delivered = bus
        .client
        .queue_receive("scooter:ota:mdb:range", 500)
        .unwrap()
        .expect("range bytes on scooter:ota:mdb:range");
    assert_eq!(&delivered[..8], &4096u64.to_le_bytes());
    assert_eq!(&delivered[8..], chunk);

    svc.advance_to(120, &mut bus.client, &mut link);
    for _ in 0..4 {
        peer_ack(&mut svc, &mut bus.client, &mut link);
        svc.pump(&mut bus.client, &mut link).unwrap();
    }
    assert_eq!(
        range_reqs(&link),
        vec![
            (4096, 16),
            (8192, 16),
            (12288, 16),
            (16384, 16),
            (20480, 16)
        ],
        "5th queued request forwarded once slot freed"
    );

    // 5. Real range_stats() read from StateKey::Ota (`fetched:mdb`, `reused:mdb`).
    bus.client
        .state_push(
            StateKey::Ota,
            &[
                ("fetched:mdb".to_string(), Val::Text("40960".to_string())),
                ("reused:mdb".to_string(), Val::Text("262144".to_string())),
            ],
        )
        .unwrap();
    let end = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_OTA_RANGE_END,
        5,
        scootie_bluetooth::ble_cbor::map([(
            "session",
            scootie_bluetooth::ble_cbor::Value::U64(u64::from(range_sess)),
        )]),
    );
    assert_eq!(end.bool_field("o"), Some(true), "range_end: {end:?}");
    let p = end.get("p").unwrap();
    assert_eq!(p.u64_field("fetched"), Some(40_960));
    assert_eq!(p.u64_field("reused"), Some(262_144));
}

#[test]
fn ota_range_dbc_component_polls_dbc_req_queue_and_routes_to_dbc_range_queue() {
    use scootie_bus::broker::Val;
    use scootie_bus::state_keys_capnp::StateKey;

    let (mut bus, mut svc, mut link) = start_service("ota-range-dbc");
    hello_owner(&mut svc, &mut bus.client, &mut link);

    let open = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_OTA_RANGE_OPEN,
        2,
        scootie_bluetooth::ble_cbor::map([
            (
                "component",
                scootie_bluetooth::ble_cbor::Value::Text("dbc".into()),
            ),
            (
                "tag",
                scootie_bluetooth::ble_cbor::Value::Text("v3.0.0".into()),
            ),
            ("size", scootie_bluetooth::ble_cbor::Value::U64(65_536)),
            (
                "sha256",
                scootie_bluetooth::ble_cbor::Value::Bytes(vec![0xCD; 32]),
            ),
        ]),
    );
    assert_eq!(open.bool_field("o"), Some(true), "dbc range_open: {open:?}");
    let range_sess = open.get("p").and_then(|p| p.u32_field("session")).unwrap();
    let ota_hash = bus.client.state_get(StateKey::Ota).unwrap();
    assert_eq!(
        ota_hash.get("range-session:dbc"),
        Some(&Val::Text("open".into()))
    );

    bus.client
        .queue_send("scooter:ota:dbc:req", b"range-req:1024:8")
        .unwrap();
    svc.advance_to(100, &mut bus.client, &mut link);
    peer_ack(&mut svc, &mut bus.client, &mut link);
    svc.pump(&mut bus.client, &mut link).unwrap();

    let ev = ctrl_responses(&link)
        .into_iter()
        .find(|v| v.text_field("ev") == Some("ota.range_req"))
        .expect("outbound ota.range_req for dbc");
    let p = ev.get("p").unwrap();
    assert_eq!(p.u64_field("offset"), Some(1024));
    assert_eq!(p.u64_field("len"), Some(8));

    let data_frame = bulk::encode_data_frame(range_sess, 1024, b"dbcchunk");
    send_message(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        CH_OTA,
        &data_frame,
    );
    let delivered = bus
        .client
        .queue_receive("scooter:ota:dbc:range", 500)
        .unwrap()
        .expect("range bytes on scooter:ota:dbc:range");
    assert_eq!(&delivered[..8], &1024u64.to_le_bytes());
    assert_eq!(&delivered[8..], b"dbcchunk");
}

#[test]
fn ota_range_map_routes_queues_progress_and_clears_map_fields() {
    use scootie_bluetooth::ble_cbor::Value;
    use scootie_bus::broker::Val;
    use scootie_bus::state_keys_capnp::StateKey;

    let (mut bus, mut svc, mut link) = start_service("ota-range-map");
    hello_owner(&mut svc, &mut bus.client, &mut link);

    // Installed map version is read from system.map-version for the
    // already-installed refusal.
    bus.client
        .state_push(
            StateKey::System,
            &[("map-version".to_string(), Val::Text("map-2026-02".into()))],
        )
        .unwrap();
    let conflict = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_OTA_RANGE_OPEN,
        2,
        scootie_bluetooth::ble_cbor::map([
            ("component", Value::Text("map".into())),
            ("tag", Value::Text("map-2026-02".into())),
            ("size", Value::U64(1 << 20)),
            ("sha256", Value::Bytes(vec![0xAB; 32])),
        ]),
    );
    assert_eq!(conflict.u64_field("e"), Some(E_CONFLICT as u64));

    // A stale terminal map status before the session opens must not be relayed.
    bus.client
        .state_push(
            StateKey::Ota,
            &[("status:map".to_string(), Val::Text("success".into()))],
        )
        .unwrap();

    let open = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_OTA_RANGE_OPEN,
        3,
        scootie_bluetooth::ble_cbor::map([
            ("component", Value::Text("map".into())),
            ("tag", Value::Text("map-2026-03".into())),
            ("size", Value::U64(1 << 20)),
            ("sha256", Value::Bytes(vec![0xAB; 32])),
        ]),
    );
    assert_eq!(open.bool_field("o"), Some(true), "map range_open: {open:?}");
    let range_sess = open.get("p").and_then(|p| p.u32_field("session")).unwrap();
    let ota_hash = bus.client.state_get(StateKey::Ota).unwrap();
    let text = |field: &str| -> Option<String> { ota_hash.get(field).map(|v| v.to_string()) };
    assert_eq!(text("range-session:map").as_deref(), Some("open"));
    assert_eq!(text("range-tag:map").as_deref(), Some("map-2026-03"));
    assert_eq!(text("range-image-size:map").as_deref(), Some("1048576"));
    assert_eq!(
        text("range-zck-sha256:map").as_deref(),
        Some("ab".repeat(32).as_str())
    );
    assert_eq!(text("range-max-in-flight:map").as_deref(), Some("4"));
    let open_cmd = bus
        .client
        .queue_receive("scooter:update:map", 500)
        .unwrap()
        .expect("mapstore open request");
    assert_eq!(
        String::from_utf8(open_cmd).unwrap(),
        "range-session:open:map-2026-03"
    );

    svc.advance_to(100, &mut bus.client, &mut link);
    peer_ack(&mut svc, &mut bus.client, &mut link);
    svc.pump(&mut bus.client, &mut link).unwrap();
    let start_dbc = bus
        .client
        .queue_receive("scooter:update", 500)
        .unwrap()
        .expect("map range open must claim the DBC lifecycle");
    assert_eq!(std::str::from_utf8(&start_dbc).unwrap(), "start-dbc");
    let progress_events = |link: &WireLink| -> Vec<scootie_bluetooth::ble_cbor::Value> {
        ctrl_responses(link)
            .into_iter()
            .filter(|v| v.text_field("ev") == Some("ota.progress"))
            .collect()
    };
    assert!(
        progress_events(&link).is_empty(),
        "stale snapshot status must not be relayed: {:?}",
        progress_events(&link)
    );

    // Mapstore progress on the `ota` hash reaches the phone as ota.progress.
    bus.client
        .state_push(
            StateKey::Ota,
            &[
                ("status:map".to_string(), Val::Text("downloading".into())),
                ("install-progress:map".to_string(), Val::Text("25".into())),
            ],
        )
        .unwrap();
    svc.advance_to(120, &mut bus.client, &mut link);
    peer_ack(&mut svc, &mut bus.client, &mut link);
    svc.pump(&mut bus.client, &mut link).unwrap();
    let progress = progress_events(&link);
    let last = progress.last().expect("downloading ota.progress");
    let p = last.get("p").unwrap();
    assert_eq!(p.text_field("phase"), Some("downloading"));
    assert_eq!(p.u64_field("pct"), Some(25));

    // A mapstore range request on scooter:ota:map:req becomes ota.range_req.
    bus.client
        .queue_send("scooter:ota:map:req", b"range-req:1024:8")
        .unwrap();
    svc.advance_to(140, &mut bus.client, &mut link);
    peer_ack(&mut svc, &mut bus.client, &mut link);
    svc.pump(&mut bus.client, &mut link).unwrap();
    let req = ctrl_responses(&link)
        .into_iter()
        .find(|v| v.text_field("ev") == Some("ota.range_req"))
        .expect("outbound ota.range_req for map");
    let p = req.get("p").unwrap();
    assert_eq!(p.u64_field("offset"), Some(1024));
    assert_eq!(p.u64_field("len"), Some(8));

    // The phone's data frame lands on scooter:ota:map:range with its offset.
    let data_frame = bulk::encode_data_frame(range_sess, 1024, b"mapchunk");
    send_message(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        CH_OTA,
        &data_frame,
    );
    let delivered = bus
        .client
        .queue_receive("scooter:ota:map:range", 500)
        .unwrap()
        .expect("range bytes on scooter:ota:map:range");
    assert_eq!(&delivered[..8], &1024u64.to_le_bytes());
    assert_eq!(&delivered[8..], b"mapchunk");

    // Terminal mapstore status reaches the phone; fetched/reused are read at
    // range_end and the map capability is cleared.
    bus.client
        .state_push(
            StateKey::Ota,
            &[
                ("fetched:map".to_string(), Val::Text("4096".into())),
                ("reused:map".to_string(), Val::Text("8192".into())),
                ("status:map".to_string(), Val::Text("success".into())),
            ],
        )
        .unwrap();
    svc.advance_to(160, &mut bus.client, &mut link);
    peer_ack(&mut svc, &mut bus.client, &mut link);
    svc.pump(&mut bus.client, &mut link).unwrap();
    let progress = progress_events(&link);
    let last = progress.last().expect("terminal ota.progress");
    assert_eq!(
        last.get("p").and_then(|p| p.text_field("phase")),
        Some("success")
    );

    let end = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_OTA_RANGE_END,
        4,
        scootie_bluetooth::ble_cbor::map([("session", Value::U64(u64::from(range_sess)))]),
    );
    assert_eq!(end.bool_field("o"), Some(true), "map range_end: {end:?}");
    let p = end.get("p").unwrap();
    assert_eq!(p.u64_field("fetched"), Some(4096));
    assert_eq!(p.u64_field("reused"), Some(8192));
    svc.advance_to(180, &mut bus.client, &mut link);
    peer_ack(&mut svc, &mut bus.client, &mut link);
    svc.pump(&mut bus.client, &mut link).unwrap();
    let complete_dbc = bus
        .client
        .queue_receive("scooter:update", 500)
        .unwrap()
        .expect("map range end must release the DBC lifecycle");
    assert_eq!(std::str::from_utf8(&complete_dbc).unwrap(), "complete-dbc");
    let ota_hash = bus.client.state_get(StateKey::Ota).unwrap();
    for field in [
        "range-session:map",
        "range-tag:map",
        "range-image-size:map",
        "range-zck-sha256:map",
        "range-max-in-flight:map",
    ] {
        assert_eq!(
            ota_hash.get(field).map(|v| v.to_string()).as_deref(),
            Some(""),
            "{field} must be cleared"
        );
    }
    let end_cmd = bus
        .client
        .queue_receive("scooter:update:map", 500)
        .unwrap()
        .expect("mapstore end request");
    assert_eq!(String::from_utf8(end_cmd).unwrap(), "range-session:end");
}

#[test]
fn map_range_session_preserves_an_existing_dbc_update_lifecycle() {
    use scootie_bluetooth::ble_cbor::Value;
    use scootie_bus::broker::Val;
    use scootie_bus::state_keys_capnp::StateKey;

    let (mut bus, mut svc, mut link) = start_service("ota-range-map-existing-dbc");
    hello_owner(&mut svc, &mut bus.client, &mut link);
    bus.client
        .state_push(
            StateKey::Vehicle,
            &[("dbc-updating".to_string(), Val::Text("true".into()))],
        )
        .unwrap();
    let open = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_OTA_RANGE_OPEN,
        2,
        scootie_bluetooth::ble_cbor::map([
            ("component", Value::Text("map".into())),
            ("tag", Value::Text("map-existing".into())),
            ("size", Value::U64(1 << 20)),
            ("sha256", Value::Bytes(vec![0xAB; 32])),
        ]),
    );
    assert_eq!(open.bool_field("o"), Some(true), "map range_open: {open:?}");
    svc.advance_to(10, &mut bus.client, &mut link);
    assert!(
        bus.client
            .queue_receive("scooter:update", 50)
            .unwrap()
            .is_none(),
        "an existing DBC lifecycle must not be re-claimed"
    );
    let session = open.get("p").and_then(|p| p.u32_field("session")).unwrap();
    let end = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_OTA_RANGE_END,
        3,
        scootie_bluetooth::ble_cbor::map([("session", Value::U64(u64::from(session)))]),
    );
    assert_eq!(end.bool_field("o"), Some(true), "map range_end: {end:?}");
    svc.advance_to(20, &mut bus.client, &mut link);
    assert!(
        bus.client
            .queue_receive("scooter:update", 50)
            .unwrap()
            .is_none(),
        "a map session that did not claim DBC must not release it"
    );
}

#[test]
fn range_capability_clear_without_a_session_covers_map_fields() {
    use scootie_bus::broker::Val;
    use scootie_bus::state_keys_capnp::StateKey;

    let (mut bus, mut svc, mut link) = start_service("ota-range-map-clear");
    hello_owner(&mut svc, &mut bus.client, &mut link);
    bus.client
        .state_push(
            StateKey::Ota,
            &[
                ("range-session:map".to_string(), Val::Text("open".into())),
                ("range-tag:map".to_string(), Val::Text("map-stale".into())),
                ("range-image-size:map".to_string(), Val::Text("1024".into())),
                (
                    "range-zck-sha256:map".to_string(),
                    Val::Text("ab".repeat(32)),
                ),
                ("range-max-in-flight:map".to_string(), Val::Text("4".into())),
            ],
        )
        .unwrap();
    link_event(
        &mut svc,
        &mut bus.client,
        &mut link,
        &[LINK_EV_DISCONNECTED],
    );
    let ota_hash = bus.client.state_get(StateKey::Ota).unwrap();
    for field in [
        "range-session:map",
        "range-tag:map",
        "range-image-size:map",
        "range-zck-sha256:map",
        "range-max-in-flight:map",
    ] {
        assert_eq!(
            ota_hash.get(field).map(|v| v.to_string()).as_deref(),
            Some(""),
            "{field} must be cleared without a local session"
        );
    }
}

#[test]
fn pre_install_idle_or_stale_error_does_not_discard_staged_swu_before_update_service_starts() {
    use scootie_bus::broker::Val;
    use scootie_bus::state_keys_capnp::StateKey;

    for (case, pre_status) in [("idle", "idle"), ("stale-error", "error")] {
        let (mut bus, mut svc, mut link) = start_service(&format!("ota-pre-{case}"));
        hello_owner(&mut svc, &mut bus.client, &mut link);

        // Real scooters always have `status:mdb` populated on the bus before a
        // BLE OTA starts ("idle" after boot, or "error" after a previous failed
        // attempt).
        bus.client
            .state_push(
                StateKey::Ota,
                &[
                    ("status:mdb".to_string(), Val::Text(pre_status.to_string())),
                    (
                        "error-message:mdb".to_string(),
                        Val::Text(if pre_status == "error" {
                            "previous failure".to_string()
                        } else {
                            String::new()
                        }),
                    ),
                ],
            )
            .unwrap();

        let open = rpc(
            &mut svc,
            &mut bus.client,
            &mut link,
            PATH_OWNER,
            M_OTA_RANGE_OPEN,
            2,
            scootie_bluetooth::ble_cbor::map([
                (
                    "tag",
                    scootie_bluetooth::ble_cbor::Value::Text("v2.0.0".into()),
                ),
                ("size", scootie_bluetooth::ble_cbor::Value::U64(1 << 20)),
                (
                    "sha256",
                    scootie_bluetooth::ble_cbor::Value::Bytes(vec![0xAB; 32]),
                ),
            ]),
        );
        assert_eq!(
            open.bool_field("o"),
            Some(true),
            "{case}: range_open: {open:?}"
        );

        let swu = b"delta-swu-manifest-bytes";
        let start = rpc(
            &mut svc,
            &mut bus.client,
            &mut link,
            PATH_OWNER,
            M_OTA_START,
            3,
            scootie_bluetooth::ble_cbor::map([
                (
                    "component",
                    scootie_bluetooth::ble_cbor::Value::Text("mdb".into()),
                ),
                (
                    "bundle_id",
                    scootie_bluetooth::ble_cbor::Value::Text("scootie-mdb-v2.0.0.swu".into()),
                ),
                (
                    "size",
                    scootie_bluetooth::ble_cbor::Value::U64(swu.len() as u64),
                ),
                (
                    "sha256",
                    scootie_bluetooth::ble_cbor::Value::Bytes(sha(swu).to_vec()),
                ),
            ]),
        );
        assert_eq!(
            start.bool_field("o"),
            Some(true),
            "{case}: start: {start:?}"
        );
        let swu_sess = start.get("p").and_then(|p| p.u32_field("session")).unwrap();
        let swu_frame = bulk::encode_data_frame(swu_sess, 0, swu);
        send_message(
            &mut svc,
            &mut bus.client,
            &mut link,
            PATH_OWNER,
            CH_OTA,
            &swu_frame,
        );

        let complete = rpc(
            &mut svc,
            &mut bus.client,
            &mut link,
            PATH_OWNER,
            M_OTA_COMPLETE,
            4,
            scootie_bluetooth::ble_cbor::map([(
                "session",
                scootie_bluetooth::ble_cbor::Value::U64(u64::from(swu_sess)),
            )]),
        );
        assert_eq!(
            complete.bool_field("o"),
            Some(true),
            "{case}: complete: {complete:?}"
        );

        // Tick scootie-bluetooth BEFORE scootie-update has woken up to change
        // `status:mdb` away from the pre-install value.
        svc.advance_to(100, &mut bus.client, &mut link);
        svc.pump(&mut bus.client, &mut link).unwrap();

        // Drain the update queue: first item is `range-session:open:v2.0.0`,
        // second is `update-from-file:<path>`, and there must be NO premature
        // `range-session:end`.
        let mut cmds = Vec::new();
        while let Ok(Some(raw)) = bus.client.queue_receive("scooter:update:mdb", 1) {
            cmds.push(String::from_utf8(raw).unwrap());
        }
        let staged = cmds
            .iter()
            .find_map(|c| c.strip_prefix("update-from-file:"))
            .unwrap_or_else(|| panic!("{case}: missing update-from-file in {cmds:?}"));
        assert!(
            std::path::Path::new(staged).exists(),
            "{case}: staged .swu {staged} was deleted before update-service could read it!"
        );
        assert!(
            !cmds.iter().any(|c| c == "range-session:end"),
            "{case}: premature range-session:end queued: {cmds:?}"
        );
        let ota_hash = bus.client.state_get(StateKey::Ota).unwrap();
        assert_eq!(
            ota_hash.get("range-session:mdb"),
            Some(&Val::Text("open".into())),
            "{case}: range session must remain open"
        );

        // Now scootie-update transitions downloading -> installing -> pending-reboot.
        for status in ["downloading", "installing", "pending-reboot"] {
            bus.client
                .state_push(
                    StateKey::Ota,
                    &[("status:mdb".to_string(), Val::Text(status.to_string()))],
                )
                .unwrap();
            svc.advance_to(250, &mut bus.client, &mut link);
            svc.pump(&mut bus.client, &mut link).unwrap();
        }
        let ota_hash = bus.client.state_get(StateKey::Ota).unwrap();
        assert_eq!(
            ota_hash.get("range-session:mdb"),
            Some(&Val::Text(String::new())),
            "{case}: range session clears once install reaches pending-reboot"
        );
    }
}

#[test]
fn tunnel_timeout_and_reconnect_release_inhibitors_range_session_and_deferred_waits() {
    use scootie_bluetooth::ble_cbor::{self, Value};
    use scootie_bluetooth::mux::SILENCE_TIMEOUT_MS;
    use scootie_bus::broker::Val;
    use scootie_bus::state_keys_capnp::StateKey;

    let (mut bus, mut svc, mut link) = start_service("tunnel-timeout-cleanup");
    hello_owner(&mut svc, &mut bus.client, &mut link);

    // 1. Open an OTA range session and OTA transfer so `ble-ota` inhibitor and
    //    `ota.range-session:mdb` are armed.
    let range_open = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_OTA_RANGE_OPEN,
        11,
        ble_cbor::map([
            ("tag", Value::Text("v9.9.9".into())),
            ("size", Value::U64(1 << 20)),
            ("sha256", Value::Bytes(vec![0x22; 32])),
        ]),
    );
    assert_eq!(range_open.bool_field("o"), Some(true), "{range_open:?}");

    let ota_start = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_OTA_START,
        12,
        ble_cbor::map([
            ("component", Value::Text("mdb".into())),
            ("bundle_id", Value::Text("scootie-mdb-v9.9.9.swu".into())),
            ("size", Value::U64(4096)),
            ("sha256", Value::Bytes(vec![0x33; 32])),
        ]),
    );
    assert_eq!(ota_start.bool_field("o"), Some(true), "{ota_start:?}");
    assert!(
        bus.client.set_has("power:inhibits", "ble-ota").unwrap(),
        "ble-ota inhibitor must be active during OTA receive"
    );
    let ota_hash = bus.client.state_get(StateKey::Ota).unwrap();
    assert_eq!(
        ota_hash.get("range-session:mdb"),
        Some(&Val::Text("open".into()))
    );

    // 2. Open a bulk file upload so `ble-files` inhibitor is also armed.
    let file_open = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_FILES_OPEN_WRITE,
        13,
        ble_cbor::map([
            ("root", Value::Text("inbox".into())),
            ("path", Value::Text("partial.bin".into())),
            ("size", Value::U64(1024)),
            ("sha256", Value::Bytes(vec![0x11; 32])),
            ("intent", Value::Text("create".into())),
        ]),
    );
    assert_eq!(file_open.bool_field("o"), Some(true), "{file_open:?}");
    let t1 = svc.now_ms() + 50;
    svc.advance_to(t1, &mut bus.client, &mut link);
    assert!(
        bus.client.set_has("power:inhibits", "ble-files").unwrap(),
        "ble-files inhibitor must be active during open bulk session"
    );

    // 3. Arm both deferred waits: `dbc_wait` (on-wait) and `keycard_wait` (keycard.add).
    for (req_id, method, p) in [
        (
            40u32,
            M_SYSTEM_DBC_POWER,
            ble_cbor::map([("action", Value::Text("on-wait".into()))]),
        ),
        (
            41u32,
            M_KEYCARD_ADD,
            ble_cbor::map([("uid", Value::Text("04aabbcc".into()))]),
        ),
    ] {
        let req = ble_cbor::map([
            ("m", Value::U64(method as u64)),
            ("i", Value::U64(req_id as u64)),
            ("p", p),
        ]);
        send_message(
            &mut svc,
            &mut bus.client,
            &mut link,
            PATH_OWNER,
            CH_CTRL,
            &ble_cbor::encode(&req),
        );
        svc.pump(&mut bus.client, &mut link).unwrap();
        peer_ack(&mut svc, &mut bus.client, &mut link);
    }
    assert_eq!(
        bus.client
            .queue_receive_tagged("scooter:hardware", 500)
            .unwrap()
            .map(|(_, payload)| payload)
            .as_deref(),
        Some(b"dashboard:on".as_slice())
    );
    assert_eq!(
        bus.client.queue_receive(Q_KEYCARD, 500).unwrap().as_deref(),
        Some(b"add:04aabbcc".as_slice())
    );

    // 4. Advance past SILENCE_TIMEOUT_MS with no inbound peer traffic -> tunnel timeout.
    let after_timeout = svc.now_ms() + SILENCE_TIMEOUT_MS + 100;
    svc.advance_to(after_timeout, &mut bus.client, &mut link);

    assert!(
        !svc.session().hello_received,
        "tunnel silence timeout must reset the session"
    );
    assert!(
        !bus.client.set_has("power:inhibits", "ble-files").unwrap(),
        "tunnel timeout must release ble-files inhibitor"
    );
    assert!(
        !bus.client.set_has("power:inhibits", "ble-ota").unwrap(),
        "tunnel timeout must release ble-ota inhibitor"
    );
    let ota_hash = bus.client.state_get(StateKey::Ota).unwrap();
    assert_eq!(
        ota_hash.get("range-session:mdb"),
        Some(&Val::Text(String::new())),
        "tunnel timeout must tear down ota.range-session:mdb"
    );

    // 5. Reconnect a fresh owner session and confirm neither `dbc_wait` nor
    //    `keycard_wait` leaked from the timed-out session.
    link.frames.clear();
    link.next_msg.clear();
    link.acked.clear();
    link.parts.clear();
    link.last_idx.clear();
    hello_owner(&mut svc, &mut bus.client, &mut link);

    // Completing the old dashboard/keycard state transitions must not emit stale replies 40/41.
    bus.client
        .state_push(
            StateKey::Vehicle,
            &[("dashboard:power".to_string(), Val::Text("on".into()))],
        )
        .unwrap();
    bus.client
        .state_push(
            StateKey::Dashboard,
            &[("ready".to_string(), Val::Text("true".into()))],
        )
        .unwrap();
    bus.client
        .state_push(
            StateKey::Keycard,
            &[("command-result".to_string(), Val::Text("ok".into()))],
        )
        .unwrap();
    svc.advance_to(svc.now_ms() + 500, &mut bus.client, &mut link);
    let replies = ctrl_responses(&link);
    assert!(
        !replies
            .iter()
            .any(|v| matches!(v.u64_field("i"), Some(40 | 41))),
        "stale deferred responses 40/41 must not fire after tunnel timeout: {replies:?}"
    );

    // A new keycard.add must be accepted (not rejected with E_UNAVAILABLE from a leaked keycard_wait).
    let req = ble_cbor::map([
        ("m", Value::U64(M_KEYCARD_ADD as u64)),
        ("i", Value::U64(50)),
        (
            "p",
            ble_cbor::map([("uid", Value::Text("04ddeeff".into()))]),
        ),
    ]);
    send_message(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        CH_CTRL,
        &ble_cbor::encode(&req),
    );
    svc.pump(&mut bus.client, &mut link).unwrap();
    assert_eq!(
        bus.client.queue_receive(Q_KEYCARD, 500).unwrap().as_deref(),
        Some(b"add:04ddeeff".as_slice()),
        "keycard_wait must have been cleared by tunnel timeout"
    );

    // 6. LINK_EV_CONNECTED without a prior DISCONNECTED also cleans up stale inhibitors/waits.
    let file_open2 = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_FILES_OPEN_WRITE,
        51,
        ble_cbor::map([
            ("root", Value::Text("inbox".into())),
            ("path", Value::Text("partial2.bin".into())),
            ("size", Value::U64(512)),
            ("sha256", Value::Bytes(vec![0x44; 32])),
            ("intent", Value::Text("create".into())),
        ]),
    );
    assert_eq!(file_open2.bool_field("o"), Some(true), "{file_open2:?}");
    svc.advance_to(svc.now_ms() + 50, &mut bus.client, &mut link);
    assert!(bus.client.set_has("power:inhibits", "ble-files").unwrap());

    link_event(&mut svc, &mut bus.client, &mut link, &connected(247));
    assert!(
        !bus.client.set_has("power:inhibits", "ble-files").unwrap(),
        "LINK_EV_CONNECTED must release stale ble-files inhibitor"
    );
}
