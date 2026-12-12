//! The pairing window and the command-origin boundary.
//!
//! `access.pairing_open` is MANAGE **and** owner path, validates `ttl_s`
//! 1..=120 and writes exactly one `0xB9 [ttl_s]` frame; a keycard
//! authentication arms the same frame with the 60 s bootstrap TTL. A BLE
//! command is tagged with the session's principal at the single latch in
//! `Service::handle_frame`, while power/bluetooth queue writes stay untagged.

mod support;

use support::*;

use scootie_bluetooth::ble_cbor::{self, Value};
use scootie_bluetooth::consts::*;
use scootie_bluetooth::mux::Role;
use scootie_bus::broker::Val;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::Origin;

fn owner_session(
    svc: &mut scootie_bluetooth::Service,
    bus: &mut scootie_bus::client::Client,
    link: &mut WireLink,
) {
    link_event(svc, bus, link, &connected(247));
    // A new connection restarts the peer's msg_id sequence too.
    link.next_msg.clear();
    link.acked.clear();
    link_event(svc, bus, link, &sec_changed(1, 3, 1));
    link_event(svc, bus, link, &tx_ready(PATH_OWNER, 247));
    let hello = rpc(
        svc,
        bus,
        link,
        PATH_OWNER,
        M_SESSION_HELLO,
        1,
        ble_cbor::map([("ver", Value::U64(1))]),
    );
    assert_eq!(hello.bool_field("o"), Some(true), "{hello:?}");
}

fn share_session(
    svc: &mut scootie_bluetooth::Service,
    bus: &mut scootie_bus::client::Client,
    link: &mut WireLink,
) -> Value {
    link_event(svc, bus, link, &connected(247));
    link.next_msg.clear();
    link.acked.clear();
    link_event(svc, bus, link, &tx_ready(PATH_SHARE, 247));
    rpc(
        svc,
        bus,
        link,
        PATH_SHARE,
        M_SESSION_HELLO,
        1,
        ble_cbor::map([("ver", Value::U64(1))]),
    )
}

/// Owner creates a grant, then a share session redeems it.
fn redeem_guest(
    svc: &mut scootie_bluetooth::Service,
    bus: &mut scootie_bus::client::Client,
    link: &mut WireLink,
    scope: u16,
) {
    owner_session(svc, bus, link);
    let created = rpc(
        svc,
        bus,
        link,
        PATH_OWNER,
        M_ACCESS_GRANT_CREATE,
        2,
        ble_cbor::map([
            ("scope", Value::U64(scope as u64)),
            ("ttl_s", Value::U64(600)),
            ("label", Value::Text("guest".into())),
        ]),
    );
    assert_eq!(created.bool_field("o"), Some(true), "{created:?}");
    let p = created.get("p").unwrap_or(&Value::Null);
    let id = p.bytes_field("id").unwrap().to_vec();
    let secret = p.bytes_field("secret").unwrap().to_vec();

    let hello = share_session(svc, bus, link);
    let hp = hello.get("p").unwrap_or(&Value::Null);
    let challenge = hp.bytes_field("challenge").expect("share challenge");
    let scooter = hp.text_field("scooter").expect("scooter id");
    let mac = scootie_bluetooth::shares::proof(&secret, scooter, &id, challenge);
    let redeemed = rpc(
        svc,
        bus,
        link,
        PATH_SHARE,
        M_ACCESS_REDEEM,
        3,
        ble_cbor::map([
            ("id", Value::Bytes(id)),
            ("proof", Value::Bytes(mac.to_vec())),
        ]),
    );
    assert_eq!(redeemed.bool_field("o"), Some(true), "{redeemed:?}");
}

fn pairing_open(
    svc: &mut scootie_bluetooth::Service,
    bus: &mut scootie_bus::client::Client,
    link: &mut WireLink,
    path: u8,
    req: u32,
    ttl: Option<u64>,
) -> Value {
    let p = match ttl {
        Some(ttl) => ble_cbor::map([("ttl_s", Value::U64(ttl))]),
        None => ble_cbor::map([]),
    };
    rpc(svc, bus, link, path, M_ACCESS_PAIRING_OPEN, req, p)
}

fn window_frames(link: &WireLink) -> Vec<Vec<u8>> {
    link.of(T_BLE_PAIRING_WINDOW)
}

fn keycard(bus: &mut scootie_bus::client::Client, tap: &str) {
    bus.state_push(
        StateKey::Keycard,
        &[
            (
                "authentication".to_string(),
                Val::Text("passed".to_string()),
            ),
            ("type".to_string(), Val::Text("scooter".to_string())),
            ("tap".to_string(), Val::Text(tap.to_string())),
        ],
    )
    .unwrap();
}

#[test]
fn owner_can_arm_and_the_frame_is_one_byte() {
    let (mut bus, mut svc, mut link) = start_service("pair-open-owner");
    owner_session(&mut svc, &mut bus.client, &mut link);
    let response = pairing_open(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        2,
        Some(30),
    );
    assert_eq!(response.bool_field("o"), Some(true), "{response:?}");
    assert_eq!(window_frames(&link), vec![vec![30]]);
}

#[test]
fn guest_with_ride_cannot_arm_a_window() {
    let (mut bus, mut svc, mut link) = start_service("pair-open-ride");
    redeem_guest(&mut svc, &mut bus.client, &mut link, SCOPE_RIDE);
    let response = pairing_open(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        9,
        Some(30),
    );
    assert_eq!(
        response.u64_field("e"),
        Some(E_DENIED as u64),
        "{response:?}"
    );
    assert!(window_frames(&link).is_empty(), "no frame may leave");
}

#[test]
fn guest_with_control_cannot_arm_a_window() {
    let (mut bus, mut svc, mut link) = start_service("pair-open-control");
    redeem_guest(&mut svc, &mut bus.client, &mut link, SCOPE_CONTROL);
    let response = pairing_open(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        9,
        Some(30),
    );
    assert_eq!(
        response.u64_field("e"),
        Some(E_DENIED as u64),
        "{response:?}"
    );
    assert!(window_frames(&link).is_empty(), "no frame may leave");
}

#[test]
fn owner_path_share_path_and_bad_ttl() {
    let (mut bus, mut svc, mut link) = start_service("pair-open-ttl");
    owner_session(&mut svc, &mut bus.client, &mut link);

    for (req, ttl) in [(10u32, Some(0u64)), (11, Some(121)), (12, None)] {
        let response = pairing_open(&mut svc, &mut bus.client, &mut link, PATH_OWNER, req, ttl);
        assert_eq!(
            response.u64_field("e"),
            Some(E_INVALID as u64),
            "{response:?}"
        );
    }
    assert!(window_frames(&link).is_empty(), "no frame may leave");

    // Owner role can never be minted on the share path by HELLO; force the
    // shape to prove the handler's path precondition, not just the scope one.
    {
        let session = svc.session_mut();
        session.path = PATH_SHARE;
        session.role = Role::Owner;
        session.scopes = SCOPE_ALL;
    }
    let response = pairing_open(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        13,
        Some(30),
    );
    assert_eq!(
        response.u64_field("e"),
        Some(E_DENIED as u64),
        "{response:?}"
    );
    assert!(window_frames(&link).is_empty(), "no frame may leave");
}

#[test]
fn a_keycard_authentication_arms_the_window() {
    let (mut bus, mut svc, mut link) = start_service("pair-bootstrap");
    keycard(&mut bus.client, "1");
    svc.pump(&mut bus.client, &mut link).unwrap();
    assert_eq!(
        window_frames(&link),
        vec![vec![PAIRING_BOOTSTRAP_TTL_S]],
        "one 0xB9 [60] per authentication"
    );
}

#[test]
fn a_repeated_authentication_does_not_rearm() {
    let (mut bus, mut svc, mut link) = start_service("pair-bootstrap-repeat");
    keycard(&mut bus.client, "1");
    svc.pump(&mut bus.client, &mut link).unwrap();
    keycard(&mut bus.client, "1");
    svc.pump(&mut bus.client, &mut link).unwrap();
    assert_eq!(
        window_frames(&link).len(),
        1,
        "an unchanged tap re-arms nothing"
    );
}

#[test]
fn a_ble_unlock_is_tagged_remote_and_a_bus_command_stays_local() {
    let (mut bus, mut svc, mut link) = start_service("origin-latch");
    redeem_guest(
        &mut svc,
        &mut bus.client,
        &mut link,
        SCOPE_RIDE | SCOPE_CONTROL,
    );

    let unlocked = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_VEHICLE_UNLOCK,
        20,
        ble_cbor::map([]),
    );
    assert_eq!(unlocked.bool_field("o"), Some(true), "{unlocked:?}");
    let (origin, verb) = bus
        .client
        .queue_receive_tagged(Q_STATE, 500)
        .unwrap()
        .expect("a state command");
    assert_eq!(verb, b"unlock");
    assert_eq!(
        origin,
        Origin::Remote {
            role: 2,
            scopes: SCOPE_VIEW | SCOPE_RIDE | SCOPE_CONTROL,
        }
    );

    // Q_POWER is not a vehicle queue: the payload must stay byte-exact even
    // while the latch reads Remote.
    let hibernate = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_VEHICLE_HIBERNATE,
        21,
        ble_cbor::map([]),
    );
    assert_eq!(hibernate.bool_field("o"), Some(true), "{hibernate:?}");
    assert_eq!(
        bus.client.queue_receive(Q_POWER, 500).unwrap().unwrap(),
        b"hibernate"
    );

    // `system.forget_bond` is MANAGE, so it needs the owner path; the latch is
    // Remote there too, and Q_BLUETOOTH must still receive plain bytes. Send
    // without pumping first: this service consumes Q_BLUETOOTH itself, and the
    // untagged verb is what it must see.
    owner_session(&mut svc, &mut bus.client, &mut link);
    let request = ble_cbor::map([
        ("m", Value::U64(M_SYSTEM_FORGET_BOND as u64)),
        ("i", Value::U64(22)),
        ("p", ble_cbor::map([])),
    ]);
    let bytes = ble_cbor::encode(&request);
    send_message(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        CH_CTRL,
        &bytes,
    );
    assert_eq!(
        bus.client.queue_receive(Q_BLUETOOTH, 500).unwrap().unwrap(),
        b"delete-bond",
        "the verb must be untagged"
    );
    svc.pump(&mut bus.client, &mut link).unwrap();
}
