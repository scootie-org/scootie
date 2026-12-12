//! TELEM deltas from real `StateDelta` notifications: the service drains the
//! bus notifications it subscribed to, and a change on `engine-ecu` reaches the
//! phone as a delta of the changed ids only.

mod support;

use support::*;

use scootie_bluetooth::ble_cbor::{self, Value};
use scootie_bluetooth::consts::*;
use scootie_bluetooth::mux::Fragment;
use scootie_bus::broker::Val;
use scootie_bus::state_keys_capnp::StateKey;

/// Every TELEM message the service wrote, decoded.
fn telem_messages(link: &WireLink) -> Vec<Value> {
    link.tunnel_out()
        .into_iter()
        .filter_map(|payload| {
            let (_, fragment) = payload.split_first()?;
            let fragment = Fragment::decode(fragment).ok()?;
            (fragment.channel == CH_TELEM)
                .then(|| ble_cbor::decode(&fragment.payload).ok())
                .flatten()
        })
        .collect()
}

#[test]
fn a_state_delta_on_engine_ecu_emits_only_the_changed_ids() {
    let (mut bus, mut svc, mut link) = start_service("telem-wiring");
    // Prime the cache before HELLO: the initial snapshot then carries both.
    bus.client
        .state_push(
            StateKey::EngineEcu,
            &[
                ("rpm".to_string(), Val::Int(1000)),
                ("speed".to_string(), Val::Int(10)),
            ],
        )
        .unwrap();
    link_event(&mut svc, &mut bus.client, &mut link, &connected(247));
    link_event(&mut svc, &mut bus.client, &mut link, &sec_changed(1, 3, 1));
    link_event(
        &mut svc,
        &mut bus.client,
        &mut link,
        &tx_ready(PATH_OWNER, 247),
    );
    let hello = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_SESSION_HELLO,
        1,
        ble_cbor::map([("ver", Value::U64(1))]),
    );
    assert_eq!(hello.bool_field("o"), Some(true), "{hello:?}");
    svc.advance_to(50, &mut bus.client, &mut link);
    let snapshot = telem_messages(&link);
    assert!(
        snapshot.iter().any(|m| m.bool_field("f") == Some(true)),
        "authenticated HELLO sends a full snapshot"
    );

    // Only rpm changes; the service must learn it from the notification.
    bus.client
        .state_push(StateKey::EngineEcu, &[("rpm".to_string(), Val::Int(1100))])
        .unwrap();
    svc.advance_to(600, &mut bus.client, &mut link);

    let deltas: Vec<Value> = telem_messages(&link)
        .into_iter()
        .filter(|m| m.bool_field("f") == Some(false))
        .collect();
    assert!(!deltas.is_empty(), "a delta was emitted");
    let mut ids = Vec::new();
    for msg in &deltas {
        if let Some(Value::Map(entries)) = msg.get("v") {
            ids.extend(entries.iter().filter_map(|(k, _)| k.as_u64()));
        }
    }
    assert_eq!(ids, vec![0x0203], "only the changed signal id");
}

#[test]
fn unauthenticated_share_session_receives_zero_telemetry() {
    let (mut bus, mut svc, mut link) = start_service("telem-anon-denied");
    bus.client
        .state_push(
            StateKey::EngineEcu,
            &[
                ("rpm".to_string(), Val::Int(1000)),
                ("speed".to_string(), Val::Int(10)),
            ],
        )
        .unwrap();
    link_event(&mut svc, &mut bus.client, &mut link, &connected(247));
    link_event(
        &mut svc,
        &mut bus.client,
        &mut link,
        &tx_ready(PATH_SHARE, 247),
    );
    let hello = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_SESSION_HELLO,
        1,
        ble_cbor::map([("ver", Value::U64(1))]),
    );
    assert_eq!(hello.bool_field("o"), Some(true), "{hello:?}");
    svc.advance_to(50, &mut bus.client, &mut link);
    bus.client
        .state_push(StateKey::EngineEcu, &[("rpm".to_string(), Val::Int(1200))])
        .unwrap();
    svc.advance_to(600, &mut bus.client, &mut link);
    assert!(
        telem_messages(&link).is_empty(),
        "unauthenticated share peers must receive zero telemetry frames"
    );
}
