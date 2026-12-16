//! Serialized keycard commands: one
//! outstanding command, its reply is the `Keycard.command-result` change, and
//! five seconds without one answers `e=8`.

mod support;

use support::*;

use scootie_bluetooth::ble_cbor::{self, Value};
use scootie_bluetooth::consts::*;
use scootie_bus::broker::Val;
use scootie_bus::state_keys_capnp::StateKey;

fn owner_session(
    svc: &mut scootie_bluetooth::Service,
    bus: &mut scootie_bus::client::Client,
    link: &mut WireLink,
) {
    link_event(svc, bus, link, &connected(247));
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

fn send_request(
    svc: &mut scootie_bluetooth::Service,
    bus: &mut scootie_bus::client::Client,
    link: &mut WireLink,
    method: u16,
    req_id: u32,
    p: Value,
) {
    let request = ble_cbor::map([
        ("m", Value::U64(method as u64)),
        ("i", Value::U64(req_id as u64)),
        ("p", p),
    ]);
    let bytes = ble_cbor::encode(&request);
    send_message(svc, bus, link, PATH_OWNER, CH_CTRL, &bytes);
    svc.pump(bus, link).unwrap();
    peer_ack(svc, bus, link);
    svc.pump(bus, link).unwrap();
}

fn response_for(link: &WireLink, req_id: u32) -> Option<Value> {
    ctrl_responses(link)
        .into_iter()
        .find(|v| v.u64_field("i") == Some(req_id as u64))
}

fn command_result(bus: &mut scootie_bus::client::Client, text: &str) {
    bus.state_push(
        StateKey::Keycard,
        &[("command-result".to_string(), Val::Text(text.to_string()))],
    )
    .unwrap();
}

/// What the driver publishes for a rejection: the prose goes to
/// `command-result`, the machine code to `command-error`.
fn command_failed(bus: &mut scootie_bus::client::Client, prose: &str, code: &str) {
    bus.state_push(
        StateKey::Keycard,
        &[
            ("command-result".to_string(), Val::Text(prose.to_string())),
            ("command-error".to_string(), Val::Text(code.to_string())),
        ],
    )
    .unwrap();
}

/// The driver's published phone-key list.
fn phone_keys(bus: &mut scootie_bus::client::Client, phones: &str) {
    bus.state_push(
        StateKey::Settings,
        &[(
            "keycard.phone-keys".to_string(),
            Val::Text(phones.to_string()),
        )],
    )
    .unwrap();
}

const FP: &str = "00112233445566778899AABBCCDDEEFF";

#[test]
fn one_keycard_command_is_outstanding_and_replies_on_the_state_change() {
    let (mut bus, mut svc, mut link) = start_service("keycard-serialize");
    owner_session(&mut svc, &mut bus.client, &mut link);

    send_request(
        &mut svc,
        &mut bus.client,
        &mut link,
        M_KEYCARD_ADD,
        20,
        ble_cbor::map([("uid", Value::Text("04a2b3c4".into()))]),
    );
    assert!(
        response_for(&link, 20).is_none(),
        "the reply waits for the driver"
    );
    assert_eq!(
        bus.client.queue_receive(Q_KEYCARD, 500).unwrap().unwrap(),
        b"add:04a2b3c4"
    );

    // A second command while the first is outstanding is refused.
    send_request(
        &mut svc,
        &mut bus.client,
        &mut link,
        M_KEYCARD_PHONE_REMOVE,
        21,
        ble_cbor::map([("fingerprint", Value::Text("AA:BB".into()))]),
    );
    let busy = response_for(&link, 21).expect("a refusal");
    assert_eq!(busy.u64_field("e"), Some(E_UNAVAILABLE as u64), "{busy:?}");
    assert!(bus.client.queue_receive(Q_KEYCARD, 1).unwrap().is_none());

    // The driver's `ok` completes the first command.
    command_result(&mut bus.client, "ok");
    let now = svc.now_ms();
    svc.advance_to(now + 1, &mut bus.client, &mut link);
    let done = response_for(&link, 20).expect("the command result");
    assert_eq!(done.bool_field("o"), Some(true), "{done:?}");

    // The slot is free again.
    send_request(
        &mut svc,
        &mut bus.client,
        &mut link,
        M_KEYCARD_REMOVE,
        22,
        ble_cbor::map([("uid", Value::Text("04a2b3c4".into()))]),
    );
    assert_eq!(
        bus.client.queue_receive(Q_KEYCARD, 500).unwrap().unwrap(),
        b"remove:04a2b3c4"
    );
    command_result(&mut bus.client, "ok");
    let now = svc.now_ms();
    svc.advance_to(now + 1, &mut bus.client, &mut link);
    assert_eq!(
        response_for(&link, 22).and_then(|v| v.bool_field("o")),
        Some(true)
    );
}

#[test]
fn a_keycard_command_times_out_after_five_seconds() {
    let (mut bus, mut svc, mut link) = start_service("keycard-timeout");
    owner_session(&mut svc, &mut bus.client, &mut link);
    send_request(
        &mut svc,
        &mut bus.client,
        &mut link,
        M_KEYCARD_ADD,
        30,
        ble_cbor::map([("uid", Value::Text("04ff".into()))]),
    );
    assert!(response_for(&link, 30).is_none());

    let now = svc.now_ms();
    svc.advance_to(now + KEYCARD_RESULT_TIMEOUT_MS, &mut bus.client, &mut link);
    let timed_out = response_for(&link, 30).expect("a timeout reply");
    assert_eq!(
        timed_out.u64_field("e"),
        Some(E_TIMEOUT as u64),
        "{timed_out:?}"
    );
}

#[test]
fn phone_remove_queues_the_drivers_only_name_and_acks_a_real_removal() {
    let (mut bus, mut svc, mut link) = start_service("keycard-phone-remove");
    bus.seed_settings();
    owner_session(&mut svc, &mut bus.client, &mut link);
    phone_keys(
        &mut bus.client,
        &format!("{FP},11223344556677889900AABBCCDDEEFF"),
    );

    // The phone sends lower-case; the driver matches upper-case hex.
    send_request(
        &mut svc,
        &mut bus.client,
        &mut link,
        M_KEYCARD_PHONE_REMOVE,
        50,
        ble_cbor::map([("fingerprint", Value::Text(FP.to_lowercase()))]),
    );
    assert!(
        response_for(&link, 50).is_none(),
        "the reply waits for the driver"
    );
    assert_eq!(
        bus.client.queue_receive(Q_KEYCARD, 500).unwrap().unwrap(),
        format!("phone:remove:{FP}").as_bytes(),
        "the driver accepts `phone:remove:<FP>` only"
    );

    // The driver publishes the shortened list, then its result.
    phone_keys(&mut bus.client, "11223344556677889900AABBCCDDEEFF");
    command_result(&mut bus.client, "ok");
    let now = svc.now_ms();
    svc.advance_to(now + 1, &mut bus.client, &mut link);
    let done = response_for(&link, 50).expect("the driver's answer");
    assert_eq!(done.bool_field("o"), Some(true), "{done:?}");
}

#[test]
fn phone_remove_fails_with_the_drivers_error_code() {
    let (mut bus, mut svc, mut link) = start_service("keycard-phone-error");
    bus.seed_settings();
    owner_session(&mut svc, &mut bus.client, &mut link);
    phone_keys(&mut bus.client, FP);
    send_request(
        &mut svc,
        &mut bus.client,
        &mut link,
        M_KEYCARD_PHONE_REMOVE,
        51,
        ble_cbor::map([("fingerprint", Value::Text(FP.into()))]),
    );
    command_failed(&mut bus.client, "error:not found", "not-found");
    let now = svc.now_ms();
    svc.advance_to(now + 1, &mut bus.client, &mut link);
    let failed = response_for(&link, 51).expect("the driver's answer");
    assert_eq!(failed.bool_field("o"), Some(false), "{failed:?}");
    assert_eq!(
        failed.u64_field("e"),
        Some(E_NOT_FOUND as u64),
        "{failed:?}"
    );
}

#[test]
fn phone_remove_does_not_trust_ok_for_a_key_that_is_still_authorized() {
    let (mut bus, mut svc, mut link) = start_service("keycard-phone-stale");
    bus.seed_settings();
    owner_session(&mut svc, &mut bus.client, &mut link);
    phone_keys(&mut bus.client, FP);
    send_request(
        &mut svc,
        &mut bus.client,
        &mut link,
        M_KEYCARD_PHONE_REMOVE,
        52,
        ble_cbor::map([("fingerprint", Value::Text(FP.into()))]),
    );
    // `ok` for some other command, or a driver that did not drop this key.
    command_result(&mut bus.client, "ok");
    let now = svc.now_ms();
    svc.advance_to(now + 1, &mut bus.client, &mut link);
    let refused = response_for(&link, 52).expect("the answer");
    assert_eq!(refused.bool_field("o"), Some(false), "{refused:?}");
    assert_eq!(
        refused.u64_field("e"),
        Some(E_INTERNAL as u64),
        "{refused:?}"
    );
}

#[test]
fn phone_remove_cannot_confirm_when_the_settings_read_fails() {
    let (mut bus, mut svc, mut link) = start_service("keycard-phone-unreadable");
    // Settings are never seeded, so every `StateKey::Settings` read is
    // refused: the driver's `ok` has no evidence behind it.
    owner_session(&mut svc, &mut bus.client, &mut link);
    assert!(
        bus.client.state_get(StateKey::Settings).is_err(),
        "the fixture needs a failed settings read"
    );
    send_request(
        &mut svc,
        &mut bus.client,
        &mut link,
        M_KEYCARD_PHONE_REMOVE,
        53,
        ble_cbor::map([("fingerprint", Value::Text(FP.into()))]),
    );
    assert_eq!(
        bus.client.queue_receive(Q_KEYCARD, 500).unwrap().unwrap(),
        format!("phone:remove:{FP}").as_bytes()
    );
    command_result(&mut bus.client, "ok");
    let now = svc.now_ms();
    svc.advance_to(now + 1, &mut bus.client, &mut link);
    let unconfirmed = response_for(&link, 53).expect("the answer");
    assert_eq!(unconfirmed.bool_field("o"), Some(false), "{unconfirmed:?}");
    assert_eq!(
        unconfirmed.u64_field("e"),
        Some(E_INTERNAL as u64),
        "an unreadable phone-key list cannot confirm the removal: {unconfirmed:?}"
    );
}

#[test]
fn alias_commands_are_neither_advertised_nor_queued() {
    let (mut bus, mut svc, mut link) = start_service("keycard-no-alias");
    owner_session(&mut svc, &mut bus.client, &mut link);

    let caps = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_SESSION_CAPABILITIES,
        60,
        ble_cbor::map([]),
    );
    let methods = match caps.get("p").and_then(|p| p.get("methods")) {
        Some(Value::Array(items)) => items.clone(),
        other => panic!("caps: {caps:?} {other:?}"),
    };
    for stale in [0x0503u64, 0x0504] {
        assert!(
            !methods.iter().any(|m| m == &Value::U64(stale)),
            "the driver has no alias command, so {stale:#x} must not be advertised"
        );
    }

    for (method, id) in [(0x0503u16, 61u32), (0x0504, 62)] {
        let refused = rpc(
            &mut svc,
            &mut bus.client,
            &mut link,
            PATH_OWNER,
            method,
            id,
            ble_cbor::map([
                ("kind", Value::Text("card".into())),
                ("id", Value::Text("04aa0000".into())),
                ("name", Value::Text("Mine".into())),
            ]),
        );
        assert_eq!(
            refused.bool_field("o"),
            Some(false),
            "{method:#x}: {refused:?}"
        );
        assert_eq!(
            refused.u64_field("e"),
            Some(E_UNKNOWN_METHOD as u64),
            "{method:#x}: {refused:?}"
        );
    }
    assert!(
        bus.client.queue_receive(Q_KEYCARD, 1).unwrap().is_none(),
        "nothing may be queued for an unsupported alias command"
    );
}

#[test]
fn keycard_list_pages_every_credential_at_32() {
    let (mut bus, mut svc, mut link) = start_service("keycard-list");
    bus.seed_settings();
    owner_session(&mut svc, &mut bus.client, &mut link);
    let cards: Vec<String> = (0..40).map(|i| format!("04aa{i:04x}")).collect();
    bus.client
        .state_push(
            StateKey::Settings,
            &[
                ("keycard.authorized".to_string(), Val::Text(cards.join(","))),
                (
                    "keycard.labels".to_string(),
                    Val::Text("{\"04AA0000\":\"Wallet Card\"}".to_string()),
                ),
            ],
        )
        .unwrap();

    let first = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_KEYCARD_LIST,
        41,
        ble_cbor::map([]),
    );
    assert_eq!(first.bool_field("o"), Some(true), "{first:?}");
    let p = first.get("p").expect("payload");
    let count = |name: &str| -> usize {
        match p.get(name) {
            Some(Value::Array(items)) => items.len(),
            _ => 0,
        }
    };
    assert_eq!(count("cards"), 32);
    assert_eq!(count("cards") + count("phones") + count("master"), 32);
    assert_eq!(p.u64_field("next"), Some(32));
    assert!(
        p.get("aliases").is_none(),
        "aliases are not a driver feature"
    );
    match p.get("labels") {
        Some(Value::Map(entries)) => assert_eq!(
            entries.iter().find_map(|(k, v)| match (k, v) {
                (Value::Text(key), Value::Text(label)) if key == "04AA0000" => Some(label.as_str()),
                _ => None,
            }),
            Some("Wallet Card")
        ),
        other => panic!("labels map missing: {other:?}"),
    }

    let second = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_KEYCARD_LIST,
        42,
        ble_cbor::map([("cursor", Value::U64(32))]),
    );
    let p = second.get("p").expect("payload");
    let count = |name: &str| -> usize {
        match p.get(name) {
            Some(Value::Array(items)) => items.len(),
            _ => 0,
        }
    };
    assert_eq!(count("cards"), 8);
    assert_eq!(p.u64_field("next"), None, "the last page has no cursor");
}
