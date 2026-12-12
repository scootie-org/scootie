//! `vehicle.*` over the RPC table: a queue item is the whole effect, and `ok`
//! precedes any state change.

mod support;

use support::*;

use scootie_bluetooth::ble_cbor::{self, Value};
use scootie_bluetooth::consts::*;

fn owner_session(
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
        ble_cbor::map([("ver", Value::U64(1))]),
    );
    assert_eq!(response.bool_field("o"), Some(true), "{response:?}");
}

#[test]
fn rpc_vehicle_unlock_lands_on_the_state_queue_before_any_state_change() {
    let (mut bus, mut svc, mut link) = start_service("rpc-vehicle");
    owner_session(&mut svc, &mut bus.client, &mut link);

    let response = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_VEHICLE_UNLOCK,
        2,
        ble_cbor::map([]),
    );
    assert_eq!(response.bool_field("o"), Some(true), "{response:?}");
    assert_eq!(response.u64_field("e"), Some(0));

    // The command was queued, not applied: the service does not write the
    // vehicle state itself. It travels tagged with the owner session (D5).
    let (origin, queued) = bus
        .client
        .queue_receive_tagged(Q_STATE, 500)
        .unwrap()
        .expect("an unlock command");
    assert_eq!(queued, b"unlock");
    assert_eq!(
        origin,
        scootie_bus::Origin::Remote {
            role: 1,
            scopes: SCOPE_ALL,
        }
    );
    let vehicle = bus
        .client
        .state_get(scootie_bus::state_keys_capnp::StateKey::Vehicle);
    let vehicle = vehicle.unwrap_or_default();
    assert!(
        !vehicle.contains_key("state"),
        "the acknowledgement must not assume the state"
    );

    // Every vehicle command maps to its own queue item.
    for (method, queue, item) in [
        (M_VEHICLE_LOCK, Q_STATE, b"lock".as_slice()),
        (M_VEHICLE_SEATBOX_OPEN, Q_SEATBOX, b"open".as_slice()),
        (M_VEHICLE_HIBERNATE, Q_POWER, b"hibernate".as_slice()),
        (M_VEHICLE_REBOOT, Q_POWER, b"reboot".as_slice()),
    ] {
        let response = rpc(
            &mut svc,
            &mut bus.client,
            &mut link,
            PATH_OWNER,
            method,
            10 + method as u32,
            ble_cbor::map([]),
        );
        assert_eq!(response.bool_field("o"), Some(true));
        let (origin, payload) = bus
            .client
            .queue_receive_tagged(queue, 500)
            .unwrap()
            .unwrap();
        assert_eq!(payload, item, "method {method:#06x}");
        // Vehicle queues carry the session's principal; Q_POWER keeps its
        // payload verbatim (its consumer reads it unmodified).
        let expected = if queue == Q_POWER {
            scootie_bus::Origin::Local
        } else {
            scootie_bus::Origin::Remote {
                role: 1,
                scopes: SCOPE_ALL,
            }
        };
        assert_eq!(origin, expected, "method {method:#06x}");
    }
}

#[test]
fn rpc_blinker_validates_its_state() {
    let (mut bus, mut svc, mut link) = start_service("rpc-blinker");
    owner_session(&mut svc, &mut bus.client, &mut link);
    let bad = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_VEHICLE_BLINKER,
        2,
        ble_cbor::map([("state", Value::Text("sideways".into()))]),
    );
    assert_eq!(bad.u64_field("e"), Some(E_INVALID as u64));
    let good = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_VEHICLE_BLINKER,
        3,
        ble_cbor::map([("state", Value::Text("left".into()))]),
    );
    assert_eq!(good.bool_field("o"), Some(true));
    let (_, payload) = bus
        .client
        .queue_receive_tagged(Q_BLINKER, 500)
        .unwrap()
        .unwrap();
    assert_eq!(payload, b"left");
}

#[test]
fn a_guest_session_is_denied_ride_control() {
    let (mut bus, mut svc, mut link) = start_service("rpc-vehicle-guest");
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
        ble_cbor::map([("ver", Value::U64(1))]),
    );
    let denied = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_VEHICLE_UNLOCK,
        2,
        ble_cbor::map([]),
    );
    assert_eq!(denied.u64_field("e"), Some(E_DENIED as u64));
    assert!(bus.client.queue_receive(Q_STATE, 1).unwrap().is_none());
}
