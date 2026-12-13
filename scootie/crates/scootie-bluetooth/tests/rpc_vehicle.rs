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
    // vehicle state itself. It travels tagged with the owner session's origin.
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
        (M_VEHICLE_WAKE, Q_POWER, b"run".as_slice()),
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

#[test]
fn dropped_hard_reboot_and_usb_mode_are_rejected_as_unknown_methods() {
    let (mut bus, mut svc, mut link) = start_service("rpc-dropped-methods");
    owner_session(&mut svc, &mut bus.client, &mut link);

    for (req_id, method, body) in [
        (20u32, 0x0208u16, ble_cbor::map([])),
        (
            21u32,
            0x0805u16,
            ble_cbor::map([("mode", Value::Text("ums".into()))]),
        ),
    ] {
        let resp = rpc(
            &mut svc,
            &mut bus.client,
            &mut link,
            PATH_OWNER,
            method,
            req_id,
            body,
        );
        assert_eq!(
            resp.bool_field("o"),
            Some(false),
            "method {method:#06x}: {resp:?}"
        );
        assert_eq!(
            resp.u64_field("e"),
            Some(E_UNKNOWN_METHOD as u64),
            "method {method:#06x}: {resp:?}"
        );
    }
    assert!(
        bus.client.queue_receive(Q_POWER, 50).unwrap().is_none(),
        "dropped methods must not enqueue anything on scooter:power"
    );
}

#[test]
fn navigation_saved_delete_removes_all_slot_keys_from_broker_and_settings_toml() {
    use scootie_bus::broker::Val;
    use scootie_bus::client::Client;
    use scootie_bus::state_keys_capnp::StateKey;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    let (mut bus, mut svc, mut link) = start_service("rpc-nav-saved-delete");
    bus.seed_settings();
    owner_session(&mut svc, &mut bus.client, &mut link);

    // Lightweight in-test RPC handler for `settings:destinations.*` and
    // `navigation.destination.*` (hosted in production by `scootie-vehicle`).
    let mut rpc_client = Client::connect(&bus.dir.join("bus.sock")).expect("connect rpc handler");
    for method in [
        "settings:destinations.destination.save",
        "settings:destinations.destination.delete",
        "navigation.destination.set",
        "navigation.destination.clear",
    ] {
        rpc_client.rpc_register(method).expect("register rpc");
    }
    let nav_calls: Arc<Mutex<Vec<(String, serde_json::Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let nav_calls_bg = Arc::clone(&nav_calls);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let rpc_thread = std::thread::spawn(move || {
        let mut next_uuid: u64 = 1;
        while !stop_bg.load(Ordering::Relaxed) {
            match rpc_client.try_next_invoke() {
                Ok(Some(inv)) => {
                    let body: serde_json::Value =
                        serde_json::from_slice(&inv.payload).unwrap_or(serde_json::Value::Null);
                    match inv.method.as_str() {
                        "settings:destinations.destination.save" => {
                            let hash = rpc_client.state_get(StateKey::Settings).unwrap_or_default();
                            let slot = (0..30).find(|s| {
                                !hash.contains_key(&format!(
                                    "dashboard.saved-locations.{s}.latitude"
                                ))
                            });
                            let Some(slot) = slot else {
                                let _ = rpc_client.rpc_reply(inv.call_id, b"", "slots full");
                                continue;
                            };
                            let uuid = format!("00000000-0000-4000-8000-{next_uuid:012x}");
                            next_uuid += 1;
                            let lat = body["latitude"].as_f64().unwrap_or(0.0).to_string();
                            let lon = body["longitude"].as_f64().unwrap_or(0.0).to_string();
                            let label = body["label"].as_str().unwrap_or("").to_string();
                            let prefix = format!("dashboard.saved-locations.{slot}");
                            let fields = vec![
                                (format!("{prefix}.uuid"), Val::Text(uuid.clone())),
                                (format!("{prefix}.latitude"), Val::Text(lat)),
                                (format!("{prefix}.longitude"), Val::Text(lon)),
                                (format!("{prefix}.label"), Val::Text(label)),
                                (
                                    format!("{prefix}.created-at"),
                                    Val::Text("2026-01-01T00:00:00Z".into()),
                                ),
                                (
                                    format!("{prefix}.last-used-at"),
                                    Val::Text("2026-01-01T00:00:00Z".into()),
                                ),
                            ];
                            rpc_client
                                .state_push(StateKey::Settings, &fields)
                                .expect("push saved location");
                            let reply = serde_json::json!({ "uuid": uuid, "id": slot });
                            let _ = rpc_client.rpc_reply(
                                inv.call_id,
                                &serde_json::to_vec(&reply).unwrap(),
                                "",
                            );
                        }
                        "settings:destinations.destination.delete" => {
                            let slot = body["id"].as_u64().unwrap_or(0);
                            let prefix = format!("dashboard.saved-locations.{slot}.");
                            let hash = rpc_client.state_get(StateKey::Settings).unwrap_or_default();
                            let clears: Vec<(String, Val)> = hash
                                .keys()
                                .filter(|k| k.starts_with(&prefix))
                                .map(|k| (k.clone(), Val::Absent))
                                .collect();
                            if !clears.is_empty() {
                                let _ = rpc_client.state_push(StateKey::Settings, &clears);
                            }
                            let _ = rpc_client.rpc_reply(inv.call_id, b"{}", "");
                        }
                        "navigation.destination.set" | "navigation.destination.clear" => {
                            nav_calls_bg.lock().unwrap().push((inv.method, body));
                            let _ = rpc_client.rpc_reply(inv.call_id, b"{}", "");
                        }
                        _ => {
                            let _ = rpc_client.rpc_reply(inv.call_id, b"", "unknown method");
                        }
                    }
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Err(_) => break,
            }
        }
    });

    // Save a destination via BLE RPC.
    let saved = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_NAV_SAVED_SAVE,
        10,
        ble_cbor::map([
            ("lat", Value::Float(52.520008)),
            ("lon", Value::Float(13.404954)),
            ("label", Value::Text("Berlin".into())),
        ]),
    );
    assert_eq!(saved.bool_field("o"), Some(true), "{saved:?}");
    let uuid = saved
        .get("p")
        .and_then(|p| p.text_field("id"))
        .expect("saved uuid")
        .to_string();
    assert!(!uuid.is_empty());

    // Confirm broker state and persisted settings.toml contain the saved slot.
    let settings = bus.client.state_get(StateKey::Settings).unwrap();
    let slot_keys_before: Vec<String> = settings
        .keys()
        .filter(|k| k.starts_with("dashboard.saved-locations.0."))
        .cloned()
        .collect();
    assert!(
        slot_keys_before.len() >= 6,
        "expected full saved-location record in slot 0, got {slot_keys_before:?}"
    );
    let toml_path = bus.dir.join("settings.toml");
    let toml_before = std::fs::read_to_string(&toml_path).expect("settings.toml persisted");
    assert!(
        toml_before.contains(&uuid),
        "settings.toml should persist saved uuid {uuid}"
    );

    // Delete the saved location via BLE RPC.
    let deleted = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_NAV_SAVED_DELETE,
        11,
        ble_cbor::map([("id", Value::Text(uuid.clone()))]),
    );
    assert_eq!(deleted.bool_field("o"), Some(true), "{deleted:?}");

    // Every `dashboard.saved-locations.0.*` key must be gone from broker state.
    let settings_after = bus.client.state_get(StateKey::Settings).unwrap();
    let slot_keys_after: Vec<String> = settings_after
        .keys()
        .filter(|k| k.starts_with("dashboard.saved-locations.0."))
        .cloned()
        .collect();
    assert!(
        slot_keys_after.is_empty(),
        "saved_delete must remove all slot keys from broker state, remaining: {slot_keys_after:?}"
    );

    // Persisted settings.toml must also have the slot keys removed.
    let toml_after = std::fs::read_to_string(&toml_path).expect("settings.toml after delete");
    assert!(
        !toml_after.contains("dashboard.saved-locations.0."),
        "settings.toml must not retain deleted slot keys:\n{toml_after}"
    );
    assert!(
        !toml_after.contains(&uuid),
        "settings.toml must not retain deleted uuid {uuid}"
    );

    // Listing saved locations is now empty, and deleting the same uuid again is NOT_FOUND.
    let listed = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_NAV_SAVED_LIST,
        12,
        ble_cbor::map([]),
    );
    assert_eq!(listed.bool_field("o"), Some(true), "{listed:?}");
    let items = listed
        .get("p")
        .and_then(|p| p.get("items"))
        .and_then(|v| match v {
            Value::Array(items) => Some(items),
            _ => None,
        })
        .expect("items array");
    assert!(items.is_empty(), "deleted location must not be listed");

    let missing = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_NAV_SAVED_DELETE,
        13,
        ble_cbor::map([("id", Value::Text(uuid))]),
    );
    assert_eq!(
        missing.u64_field("e"),
        Some(E_NOT_FOUND as u64),
        "{missing:?}"
    );

    // Exercise BLE -> navigation.destination.{set,clear} delegation as well.
    let set_resp = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_NAV_DESTINATION_SET,
        14,
        ble_cbor::map([
            ("lat", Value::Float(52.52)),
            ("lon", Value::Float(13.405)),
            ("label", Value::Text("Home".into())),
        ]),
    );
    assert_eq!(set_resp.bool_field("o"), Some(true), "{set_resp:?}");

    let clear_resp = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_NAV_DESTINATION_CLEAR,
        15,
        ble_cbor::map([]),
    );
    assert_eq!(clear_resp.bool_field("o"), Some(true), "{clear_resp:?}");

    let recorded = nav_calls.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].0, "navigation.destination.set");
    assert_eq!(recorded[0].1["label"], "Home");
    assert_eq!(recorded[1].0, "navigation.destination.clear");
    drop(recorded);

    stop.store(true, Ordering::Relaxed);
    let _ = rpc_thread.join();
}
