//! Fragment sizing halves: MTU 247 gives
//! 238-byte CTRL payloads, MTU 23 gives 14-byte ones.

mod support;

use support::*;

use scootie_bluetooth::ble_cbor::{self, Value};
use scootie_bluetooth::consts::*;
use scootie_bluetooth::mux::Fragment;

fn hello(
    svc: &mut scootie_bluetooth::Service,
    bus: &mut scootie_bus::client::Client,
    link: &mut WireLink,
) {
    link_event(svc, bus, link, &sec_changed(1, 3, 1));
    let response = rpc(
        svc,
        bus,
        link,
        PATH_OWNER,
        M_SESSION_HELLO,
        1,
        ble_cbor::map([("ver", Value::U64(1))]),
    );
    assert_eq!(response.bool_field("o"), Some(true));
}

/// Payload lengths of the CTRL fragments written since `since`.
fn ctrl_lengths_since(link: &WireLink, since: usize) -> Vec<usize> {
    link.frames[since..]
        .iter()
        .filter(|(id, _)| *id == T_BLE_TUNNEL_OUT)
        .filter_map(|(_, payload)| {
            let (_, fragment) = payload.split_first()?;
            let fragment = Fragment::decode(fragment).ok()?;
            (fragment.channel == CH_CTRL).then_some(fragment.payload.len())
        })
        .collect()
}

fn capabilities(
    svc: &mut scootie_bluetooth::Service,
    bus: &mut scootie_bus::client::Client,
    link: &mut WireLink,
    req: u32,
) -> Value {
    rpc(
        svc,
        bus,
        link,
        PATH_OWNER,
        M_SESSION_CAPABILITIES,
        req,
        ble_cbor::map([]),
    )
}

#[test]
fn connected_247_emits_238_byte_fragments_and_23_emits_14() {
    let (mut bus, mut svc, mut link) = start_service("halves");
    link_event(&mut svc, &mut bus.client, &mut link, &connected(247));
    link_event(
        &mut svc,
        &mut bus.client,
        &mut link,
        &tx_ready(PATH_OWNER, 247),
    );
    hello(&mut svc, &mut bus.client, &mut link);
    assert_eq!(svc.session().max_fragment(), 244);

    // `session.capabilities` is larger than one fragment, so it exercises the
    // splitter.
    let before = link.frames.len();
    let caps = capabilities(&mut svc, &mut bus.client, &mut link, 2);
    assert_eq!(caps.bool_field("o"), Some(true));
    let lengths = ctrl_lengths_since(&link, before);
    assert!(
        lengths.len() > 1,
        "the response must be fragmented: {lengths:?}"
    );
    assert!(
        lengths[..lengths.len() - 1].iter().all(|n| *n == 238),
        "MTU 247 fragments carry 238 payload bytes: {lengths:?}"
    );
    assert!(*lengths.last().unwrap() <= 238);

    // MTU 23: max_fragment 20, payload 14.
    link_event(&mut svc, &mut bus.client, &mut link, &mtu_changed(23));
    assert_eq!(svc.session().max_fragment(), 20);
    // A small VIEW response still spans several 14-byte fragments.
    let before = link.frames.len();
    let status = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_OTA_STATUS,
        3,
        ble_cbor::map([]),
    );
    assert_eq!(status.bool_field("o"), Some(true), "{status:?}");
    let lengths = ctrl_lengths_since(&link, before);
    assert!(!lengths.is_empty());
    assert!(
        lengths[..lengths.len() - 1].iter().all(|n| *n == 14),
        "MTU 23 fragments carry 14 payload bytes: {lengths:?}"
    );
    assert!(*lengths.last().unwrap() <= 14);
}

#[test]
fn tx_ready_before_the_caps_gate_writes_nothing() {
    // A fresh service that never saw LINK_CAP_TUNNEL must not answer.
    let mut bus = TestBus::new("halves-gate");
    let dir = bus.dir.clone();
    let mut svc = scootie_bluetooth::Service::new(scootie_bluetooth::Config {
        staging_dir: dir.join("ota"),
        ..scootie_bluetooth::Config::default()
    });
    let mut link = WireLink::default();
    svc.start(0, &mut bus.client, &mut link).unwrap();
    link_event(&mut svc, &mut bus.client, &mut link, &connected(247));
    link_event(
        &mut svc,
        &mut bus.client,
        &mut link,
        &tx_ready(PATH_OWNER, 247),
    );
    let fragment = Fragment {
        channel: CH_CTRL,
        flags: FRAG_FIRST | FRAG_LAST,
        msg_id: 0,
        frag_idx: 0,
        payload: b"ignored".to_vec(),
    };
    let mut payload = vec![PATH_OWNER];
    payload.extend_from_slice(&fragment.encode());
    svc.handle_frame(T_BLE_TUNNEL_IN, &payload, &mut bus.client, &mut link)
        .unwrap();
    assert!(link.tunnel_out().is_empty(), "0xB7 before LINK_CAP_TUNNEL");
}
