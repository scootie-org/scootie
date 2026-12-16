//! Access grants over the RPC table:
//! a real `access.redeem` through `dispatch`, the per-call re-check that
//! demotes a guest, the five-failure end, and `capabilities.telemetry` at the
//! smallest MTU.

mod support;

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use support::*;

use scootie_bluetooth::ble_cbor::{self, Value};
use scootie_bluetooth::consts::*;
use scootie_bluetooth::shares::proof;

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
    mtu: u16,
) -> Value {
    link_event(svc, bus, link, &connected(mtu));
    // A new connection restarts the peer's msg_id sequence too.
    link.next_msg.clear();
    link.acked.clear();
    link_event(svc, bus, link, &tx_ready(PATH_SHARE, mtu));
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

/// The response payload (`p`) of an RPC envelope.
fn payload(response: &Value) -> &Value {
    response.get("p").unwrap_or(&Value::Null)
}

fn create_grant(
    svc: &mut scootie_bluetooth::Service,
    bus: &mut scootie_bus::client::Client,
    link: &mut WireLink,
    req: u32,
) -> (Vec<u8>, Vec<u8>) {
    let response = rpc(
        svc,
        bus,
        link,
        PATH_OWNER,
        M_ACCESS_GRANT_CREATE,
        req,
        ble_cbor::map([
            ("scope", Value::U64(SCOPE_RIDE as u64)),
            ("ttl_s", Value::U64(600)),
            ("label", Value::Text("guest".into())),
        ]),
    );
    assert_eq!(response.bool_field("o"), Some(true), "{response:?}");
    let p = payload(&response);
    (
        p.bytes_field("id").unwrap().to_vec(),
        p.bytes_field("secret").unwrap().to_vec(),
    )
}

fn redeem(
    svc: &mut scootie_bluetooth::Service,
    bus: &mut scootie_bus::client::Client,
    link: &mut WireLink,
    req: u32,
    hello: &Value,
    id: &[u8],
    secret: &[u8],
) -> Value {
    let p = payload(hello);
    let challenge = p.bytes_field("challenge").expect("share challenge");
    let scooter = p.text_field("scooter").expect("scooter id");
    let mac = proof(secret, scooter, id, challenge);
    rpc(
        svc,
        bus,
        link,
        PATH_SHARE,
        M_ACCESS_REDEEM,
        req,
        ble_cbor::map([
            ("id", Value::Bytes(id.to_vec())),
            ("proof", Value::Bytes(mac.to_vec())),
        ]),
    )
}

fn events(link: &WireLink) -> Vec<String> {
    ctrl_responses(link)
        .into_iter()
        .filter_map(|v| v.text_field("ev").map(|s| s.to_string()))
        .collect()
}

#[test]
fn access_redeem_through_dispatch_grants_view_plus_its_scope() {
    let (mut bus, mut svc, mut link) = start_service("access-redeem");
    owner_session(&mut svc, &mut bus.client, &mut link);
    let (id, secret) = create_grant(&mut svc, &mut bus.client, &mut link, 2);

    let hello = share_session(&mut svc, &mut bus.client, &mut link, 247);
    let redeemed = redeem(
        &mut svc,
        &mut bus.client,
        &mut link,
        3,
        &hello,
        &id,
        &secret,
    );
    assert_eq!(redeemed.bool_field("o"), Some(true), "{redeemed:?}");
    assert_eq!(payload(&redeemed).text_field("role"), Some("guest"));
    assert_eq!(
        payload(&redeemed).u64_field("scopes"),
        Some((SCOPE_VIEW | SCOPE_RIDE) as u64)
    );

    // The redeemed grant can act: unlock reaches the state queue, tagged with
    // the session's principal origin.
    let unlock = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_VEHICLE_UNLOCK,
        4,
        ble_cbor::map([]),
    );
    assert_eq!(unlock.bool_field("o"), Some(true), "{unlock:?}");
    let (origin, verb) = bus
        .client
        .queue_receive_tagged(Q_STATE, 500)
        .unwrap()
        .unwrap();
    assert_eq!(verb, b"unlock");
    assert_eq!(
        origin,
        scootie_bus::Origin::Remote {
            role: 2,
            scopes: SCOPE_VIEW | SCOPE_RIDE,
        }
    );
}

#[test]
fn a_revoked_grant_denies_the_call_and_revokes_view_too() {
    let (mut bus, mut svc, mut link) = start_service("access-revoked");
    owner_session(&mut svc, &mut bus.client, &mut link);
    let (id, secret) = create_grant(&mut svc, &mut bus.client, &mut link, 2);
    let hello = share_session(&mut svc, &mut bus.client, &mut link, 247);
    let redeemed = redeem(
        &mut svc,
        &mut bus.client,
        &mut link,
        3,
        &hello,
        &id,
        &secret,
    );
    assert_eq!(redeemed.bool_field("o"), Some(true), "{redeemed:?}");

    // The owner's store revokes it while the guest session lives.
    let id_hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
    svc.shares_mut().revoke(&id_hex).unwrap();

    let denied = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_VEHICLE_UNLOCK,
        4,
        ble_cbor::map([]),
    );
    assert_eq!(denied.u64_field("e"), Some(E_DENIED as u64), "{denied:?}");
    assert!(
        events(&link).iter().any(|e| e == "session.revoked"),
        "event: {:?}",
        events(&link)
    );
    // After revocation, demoted anonymous sessions lose VIEW too so zero vehicle info leaks.
    let version = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_SYSTEM_VERSION,
        5,
        ble_cbor::map([]),
    );
    assert_eq!(version.u64_field("e"), Some(E_DENIED as u64), "{version:?}");
}

#[test]
fn an_expired_grant_answers_expired_and_demotes() {
    let epoch = Arc::new(AtomicI64::new(1_000));
    let (mut bus, mut svc, mut link) = start_service("access-expired");
    let clock = Arc::clone(&epoch);
    svc.set_epoch_source(move || clock.load(Ordering::Relaxed));
    owner_session(&mut svc, &mut bus.client, &mut link);
    let response = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_ACCESS_GRANT_CREATE,
        2,
        ble_cbor::map([
            ("scope", Value::U64(SCOPE_RIDE as u64)),
            ("ttl_s", Value::U64(5)),
            ("label", Value::Text("short".into())),
        ]),
    );
    assert_eq!(response.bool_field("o"), Some(true), "{response:?}");
    let p = payload(&response);
    let id = p.bytes_field("id").unwrap().to_vec();
    let secret = p.bytes_field("secret").unwrap().to_vec();

    let hello = share_session(&mut svc, &mut bus.client, &mut link, 247);
    let redeemed = redeem(
        &mut svc,
        &mut bus.client,
        &mut link,
        3,
        &hello,
        &id,
        &secret,
    );
    assert_eq!(redeemed.bool_field("o"), Some(true), "{redeemed:?}");

    epoch.store(1_010, Ordering::Relaxed);
    let expired = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_VEHICLE_UNLOCK,
        4,
        ble_cbor::map([]),
    );
    assert_eq!(
        expired.u64_field("e"),
        Some(E_EXPIRED as u64),
        "{expired:?}"
    );
    assert!(events(&link).iter().any(|e| e == "session.revoked"));
}

#[test]
fn five_failed_redeems_end_the_session() {
    let (mut bus, mut svc, mut link) = start_service("access-failures");
    owner_session(&mut svc, &mut bus.client, &mut link);
    let (id, _secret) = create_grant(&mut svc, &mut bus.client, &mut link, 2);
    let hello = share_session(&mut svc, &mut bus.client, &mut link, 247);
    let p = payload(&hello);
    let challenge = p.bytes_field("challenge").unwrap();
    let scooter = p.text_field("scooter").unwrap();
    let wrong = proof(
        b"not-the-secret-not-the-secret-32!",
        scooter,
        &id,
        challenge,
    );

    let mut last = Value::Null;
    for attempt in 0..5u32 {
        last = rpc(
            &mut svc,
            &mut bus.client,
            &mut link,
            PATH_SHARE,
            M_ACCESS_REDEEM,
            10 + attempt,
            ble_cbor::map([
                ("id", Value::Bytes(id.clone())),
                ("proof", Value::Bytes(wrong.to_vec())),
            ]),
        );
        assert_eq!(last.bool_field("o"), Some(false), "attempt {attempt}");
    }
    assert_eq!(last.u64_field("e"), Some(E_DENIED as u64));
    assert!(!svc.session().hello_received, "the session ended");
    assert!(svc.session().grant.is_none());
}

#[test]
fn capabilities_report_telemetry_off_at_mtu_23() {
    let (mut bus, mut svc, mut link) = start_service("access-caps");
    share_session(&mut svc, &mut bus.client, &mut link, 247);
    // The link renegotiates down to the minimum MTU: TELEM needs one whole
    // message inside one fragment, so capabilities must say off.
    link_event(&mut svc, &mut bus.client, &mut link, &mtu_changed(23));
    let caps = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_SESSION_CAPABILITIES,
        2,
        ble_cbor::map([]),
    );
    assert_eq!(caps.bool_field("o"), Some(true), "{caps:?}");
    let p = payload(&caps);
    assert_eq!(p.u64_field("max_fragment"), Some(20), "{caps:?}");
    assert_eq!(p.bool_field("telemetry"), Some(false), "{caps:?}");
}

// --------------------------------------------------------- one entry point

/// SEC-4: a guest holding every non-MANAGE scope still cannot reach a MANAGE
/// method — the table row is the decision, so a new MANAGE method is covered
/// the moment it is added.
#[test]
fn guest_cannot_reach_any_manage_method() {
    let guest = scootie_access::Principal::share_path(SCOPE_VIEW | SCOPE_RIDE | SCOPE_CONTROL);
    let manage: Vec<(u16, &str)> = METHODS
        .iter()
        .filter(|(_, _, scope)| *scope == SCOPE_MANAGE)
        .map(|(id, name, _)| (*id, *name))
        .collect();
    assert!(manage.len() > 10, "sanity: {} MANAGE rows", manage.len());
    for (id, name) in manage {
        assert_eq!(
            scootie_access::authorize(&guest, scootie_access::MethodId(id)),
            Err(scootie_access::E_DENIED),
            "{name} ({id:#06x}) must be MANAGE-only"
        );
    }
}

#[test]
fn pairing_open_is_manage() {
    let row = METHODS
        .iter()
        .find(|(id, _, _)| *id == M_ACCESS_PAIRING_OPEN)
        .expect("access.pairing_open is in the table");
    assert_eq!(row.1, "access.pairing_open");
    assert_eq!(row.2, SCOPE_MANAGE);
}

/// SEC-6: the methods intercepted before `rpc::dispatch` are authorized by the
/// same entry point as everything else.
#[test]
fn anonymous_is_denied_view_and_intercepted_control_methods() {
    let (mut bus, mut svc, mut link) = start_service("access-intercepted");
    share_session(&mut svc, &mut bus.client, &mut link, 247);
    assert_eq!(
        svc.session().scopes,
        0,
        "an unredeemed share session has zero scopes"
    );

    // VIEW methods (telemetry, settings, saved places) must be denied before redemption.
    for (req_id, method) in [
        (10, M_TELEMETRY_SUBSCRIBE),
        (11, M_TELEMETRY_SNAPSHOT),
        (12, M_SETTINGS_GET),
        (13, M_NAV_SAVED_LIST),
        (14, M_VEHICLE_SEATBOX_OPEN),
        (15, M_VEHICLE_ALARM),
    ] {
        let resp = rpc(
            &mut svc,
            &mut bus.client,
            &mut link,
            PATH_SHARE,
            method,
            req_id,
            ble_cbor::map([]),
        );
        assert_eq!(
            resp.u64_field("e"),
            Some(E_DENIED as u64),
            "method {method:#06x}: {resp:?}"
        );
    }

    let dbc = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_SYSTEM_DBC_POWER,
        2,
        ble_cbor::map([("action", Value::Text("on".into()))]),
    );
    assert_eq!(dbc.u64_field("e"), Some(E_DENIED as u64), "{dbc:?}");

    let ltc = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_SYSTEM_LTC,
        3,
        ble_cbor::map([("action", Value::Text("enable".into()))]),
    );
    assert_eq!(ltc.u64_field("e"), Some(E_DENIED as u64), "{ltc:?}");

    let time = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_SYSTEM_TIME_SET,
        4,
        ble_cbor::map([("epoch_ms", Value::U64(1_700_000_000_000))]),
    );
    assert_eq!(time.u64_field("e"), Some(E_DENIED as u64), "{time:?}");

    // Nothing reached the link for LTC/time, and nothing reached the hardware
    // queue for DBC: the denial happened at the entry point.
    assert!(
        link.of(T_LTC_CONTROL as u8).is_empty(),
        "an LTC frame was written"
    );
    assert!(
        bus.client
            .queue_receive("scooter:hardware", 50)
            .unwrap()
            .is_none(),
        "a hardware command was queued"
    );
}

/// SEC-7: `e=2` is answered before any authorization, for every principal.
#[test]
fn unknown_method_is_e2_before_any_authorization() {
    let (mut bus, mut svc, mut link) = start_service("access-unknown");

    // Anonymous/VIEW.
    share_session(&mut svc, &mut bus.client, &mut link, 247);
    let unknown = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        0x7FFF,
        2,
        ble_cbor::map([]),
    );
    assert_eq!(unknown.u64_field("e"), Some(2), "{unknown:?}");
    let manage = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_ACCESS_GRANT_CREATE,
        3,
        ble_cbor::map([
            ("scope", Value::U64(SCOPE_RIDE as u64)),
            ("ttl_s", Value::U64(60)),
            ("label", Value::Text("x".into())),
        ]),
    );
    assert_eq!(manage.u64_field("e"), Some(E_DENIED as u64), "{manage:?}");

    // The owner: unknown is never a scope verdict.
    owner_session(&mut svc, &mut bus.client, &mut link);
    let unknown = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        0x7FFF,
        4,
        ble_cbor::map([]),
    );
    assert_eq!(unknown.u64_field("e"), Some(2), "{unknown:?}");
}

#[test]
fn link_connected_formats_peer_mac_msb_first_and_tx_disabled_respects_path() {
    let (mut bus, mut svc, mut link) = start_service("link-events-path-mac");
    owner_session(&mut svc, &mut bus.client, &mut link);

    // `connected()` sends SoftDevice LSB-first bytes [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF];
    // formatted MSB-first it must be "ff:ee:dd:cc:bb:aa".
    assert_eq!(svc.session().peer, "ff:ee:dd:cc:bb:aa");
    assert!(svc.session().hello_received);
    assert_eq!(svc.session().path, PATH_OWNER);

    // TX_DISABLED for the unrelated PATH_SHARE must NOT tear down the active PATH_OWNER session.
    link_event(
        &mut svc,
        &mut bus.client,
        &mut link,
        &[LINK_EV_TX_DISABLED, PATH_SHARE],
    );
    assert!(
        svc.session().hello_received,
        "TX_DISABLED on another path must not close the active session"
    );

    // TX_DISABLED for the matching PATH_OWNER tears down the session.
    link_event(
        &mut svc,
        &mut bus.client,
        &mut link,
        &[LINK_EV_TX_DISABLED, PATH_OWNER],
    );
    assert!(
        !svc.session().hello_received,
        "TX_DISABLED on the active path must end the session"
    );
}

#[test]
fn control_guest_cannot_write_or_read_manage_settings_keys() {
    let (mut bus, mut svc, mut link) = start_service("settings-rbac-guest");
    bus.seed_settings();
    // Owner creates a guest grant with every non-MANAGE grantable scope.
    owner_session(&mut svc, &mut bus.client, &mut link);
    let created = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_ACCESS_GRANT_CREATE,
        10,
        ble_cbor::map([
            ("scope", Value::U64((SCOPE_RIDE | SCOPE_CONTROL) as u64)),
            ("ttl_s", Value::U64(600)),
            ("label", Value::Text("guest".into())),
        ]),
    );
    assert_eq!(created.bool_field("o"), Some(true), "{created:?}");
    let p = payload(&created);
    let id = p.bytes_field("id").unwrap().to_vec();
    let secret = p.bytes_field("secret").unwrap().to_vec();

    // Seed a secret value as owner before switching to the guest session.
    for (req_id, key, val) in [
        (11, "keycard.masters", "04A1B2C3"),
        (12, "cellular.sim-pin", "1234"),
        (13, "dashboard.hop-on-combo", "LRLR"),
    ] {
        let resp = rpc(
            &mut svc,
            &mut bus.client,
            &mut link,
            PATH_OWNER,
            M_SETTINGS_SET,
            req_id,
            ble_cbor::map([
                ("key", Value::Text(key.into())),
                ("value", Value::Text(val.into())),
            ]),
        );
        assert_eq!(
            resp.bool_field("o"),
            Some(true),
            "owner set {key}: {resp:?}"
        );
        peer_ack(&mut svc, &mut bus.client, &mut link);
    }

    // Disconnect owner and connect guest on share path.
    link_event(
        &mut svc,
        &mut bus.client,
        &mut link,
        &[LINK_EV_DISCONNECTED],
    );
    link.parts.clear();
    link.last_idx.clear();
    let hello = share_session(&mut svc, &mut bus.client, &mut link, 247);
    let redeemed = redeem(
        &mut svc,
        &mut bus.client,
        &mut link,
        20,
        &hello,
        &id,
        &secret,
    );
    assert_eq!(redeemed.bool_field("o"), Some(true), "redeem: {redeemed:?}");
    peer_ack_on(&mut svc, &mut bus.client, &mut link, PATH_SHARE);

    // CONTROL-scoped guest MUST be denied writing any MANAGE setting (including
    // vehicle/power/ECU/battery/USB safety keys outside the narrow CONTROL allowlist).
    for (idx, (key, val)) in [
        ("keycard.masters", "DEADBEEF"),
        ("keycard.authorized", "DEADBEEF"),
        ("keycard.phone-keys", "00"),
        ("updates.mdb.releases-url", "https://evil.example/releases"),
        ("updates.dbc.releases-url", "https://evil.example/releases"),
        ("updates.mdb.channel", "nightly"),
        ("cellular.sim-pin", "9999"),
        ("cellular.password", "pw"),
        ("dashboard.hop-on-combo", "RRRR"),
        ("internal.trip-counter", "0"),
        ("alarm.enabled", "false"),
        ("scooter.usb0-policy", "always-on"),
        ("pm.hibernation-timer", "0"),
        ("scooter.max-voltage-delta", "5000"),
        ("engine-ecu.boost", "true"),
        ("cloud.enabled", "true"),
        ("cloud.identifier", "VEHICLE-2"),
        ("cloud.server-url", "wss://evil.example/ws"),
        ("cloud.token", "stolen"),
        ("dashboard.saved-locations.0.label", "hacked"),
    ]
    .iter()
    .enumerate()
    {
        let resp = rpc(
            &mut svc,
            &mut bus.client,
            &mut link,
            PATH_SHARE,
            M_SETTINGS_SET,
            30 + idx as u32,
            ble_cbor::map([
                ("key", Value::Text((*key).into())),
                ("value", Value::Text((*val).into())),
            ]),
        );
        assert_eq!(
            resp.u64_field("e"),
            Some(E_DENIED as u64),
            "guest must not write {key}: {resp:?}"
        );
        peer_ack_on(&mut svc, &mut bus.client, &mut link, PATH_SHARE);
    }

    // Non-allowlisted keys (credentials, saved locations, cellular, ECU, etc.)
    // must also be denied on settings.get for guests.
    for (idx, key) in [
        "keycard.masters",
        "keycard.authorized",
        "keycard.phone-keys",
        "cellular.sim-pin",
        "cellular.password",
        "cellular.apn",
        "dashboard.hop-on-combo",
        "dashboard.saved-locations.0.label",
        "engine-ecu.boost",
        "scooter.usb0-policy",
        "cloud.enabled",
        "cloud.identifier",
        "cloud.server-url",
        "cloud.token",
    ]
    .iter()
    .enumerate()
    {
        let resp = rpc(
            &mut svc,
            &mut bus.client,
            &mut link,
            PATH_SHARE,
            M_SETTINGS_GET,
            60 + idx as u32,
            ble_cbor::map([("keys", Value::Array(vec![Value::Text((*key).into())]))]),
        );
        assert_eq!(
            resp.u64_field("e"),
            Some(E_DENIED as u64),
            "guest must not read {key}: {resp:?}"
        );
        peer_ack_on(&mut svc, &mut bus.client, &mut link, PATH_SHARE);
    }

    // Saved-location RPCs require MANAGE so guests cannot read or mutate saved places.
    for (req_id, method, body) in [
        (80u32, M_NAV_SAVED_LIST, ble_cbor::map([])),
        (
            81,
            M_NAV_SAVED_SAVE,
            ble_cbor::map([
                ("lat", Value::Float(52.52)),
                ("lon", Value::Float(13.405)),
                ("label", Value::Text("Home".into())),
            ]),
        ),
        (
            82,
            M_NAV_SAVED_DELETE,
            ble_cbor::map([(
                "id",
                Value::Text("00000000-0000-0000-0000-000000000000".into()),
            )]),
        ),
    ] {
        let resp = rpc(
            &mut svc,
            &mut bus.client,
            &mut link,
            PATH_SHARE,
            method,
            req_id,
            body,
        );
        assert_eq!(
            resp.u64_field("e"),
            Some(E_DENIED as u64),
            "guest must be denied saved-locations method {method:#06x}: {resp:?}"
        );
        peer_ack_on(&mut svc, &mut bus.client, &mut link, PATH_SHARE);
    }

    // Allowlisted VIEW-only read (e.g. alarm.enabled) succeeds even though writing it is denied.
    let alarm_get = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_SETTINGS_GET,
        85,
        ble_cbor::map([(
            "keys",
            Value::Array(vec![Value::Text("alarm.enabled".into())]),
        )]),
    );
    assert_eq!(
        alarm_get.bool_field("o"),
        Some(true),
        "guest get alarm.enabled: {alarm_get:?}"
    );
    peer_ack_on(&mut svc, &mut bus.client, &mut link, PATH_SHARE);

    // Non-privileged CONTROL settings remain writable and readable by the guest.
    let ok_set = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_SETTINGS_SET,
        90,
        ble_cbor::map([
            ("key", Value::Text("dashboard.theme".into())),
            ("value", Value::Text("dark".into())),
        ]),
    );
    assert_eq!(
        ok_set.bool_field("o"),
        Some(true),
        "guest set theme: {ok_set:?}"
    );

    let ok_get = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_SETTINGS_GET,
        91,
        ble_cbor::map([(
            "keys",
            Value::Array(vec![Value::Text("dashboard.theme".into())]),
        )]),
    );
    assert_eq!(
        ok_get.bool_field("o"),
        Some(true),
        "guest get theme: {ok_get:?}"
    );
    assert_eq!(payload(&ok_get).text_field("dashboard.theme"), Some("dark"));
}

#[test]
fn root_password_set_rpc_enforces_owner_path_validation_and_preserves_shadow_inode() {
    use std::os::unix::fs::MetadataExt;

    let (mut bus, mut svc, mut link) = start_service("root-password-rpc");
    let hash_path = bus.dir.join("root-password.hash");
    let tpl_path = bus.dir.join("shadow.default");
    let rt_path = bus.dir.join("shadow");
    std::fs::write(&tpl_path, "root::0:0:99999:7:::\ndaemon:!:0:0:99999:7:::\n").unwrap();
    std::fs::write(&rt_path, "root::0:0:99999:7:::\ndaemon:!:0:0:99999:7:::\n").unwrap();
    let original_ino = std::fs::metadata(&rt_path).unwrap().ino();

    // Owner creates a guest grant (RIDE|CONTROL) to test guest rejection first.
    owner_session(&mut svc, &mut bus.client, &mut link);
    let created = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_ACCESS_GRANT_CREATE,
        2,
        ble_cbor::map([
            ("scope", Value::U64((SCOPE_RIDE | SCOPE_CONTROL) as u64)),
            ("ttl_s", Value::U64(600)),
            ("label", Value::Text("guest".into())),
        ]),
    );
    assert_eq!(created.bool_field("o"), Some(true), "{created:?}");
    let p = payload(&created);
    let id = p.bytes_field("id").unwrap().to_vec();
    let secret = p.bytes_field("secret").unwrap().to_vec();

    // Owner rejects short, control-char, and missing passwords with E_INVALID.
    for (req_id, body) in [
        (
            3u32,
            ble_cbor::map([("password", Value::Text("abc".into()))]),
        ),
        (
            4,
            ble_cbor::map([("password", Value::Text("good\npass".into()))]),
        ),
        (
            5,
            ble_cbor::map([("password", Value::Text("good\0pass".into()))]),
        ),
        (6, ble_cbor::map([])),
    ] {
        let resp = rpc(
            &mut svc,
            &mut bus.client,
            &mut link,
            PATH_OWNER,
            M_SYSTEM_ROOT_PASSWORD_SET,
            req_id,
            body,
        );
        assert_eq!(
            resp.u64_field("e"),
            Some(E_INVALID as u64),
            "invalid password req {req_id}: {resp:?}"
        );
    }
    assert!(!hash_path.exists(), "invalid password must not write hash");

    // Owner succeeds with a valid password, persisting the hash and updating
    // the runtime shadow in-place while preserving its inode.
    let ok = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_SYSTEM_ROOT_PASSWORD_SET,
        7,
        ble_cbor::map([("password", Value::Text("s3cur3-scootie".into()))]),
    );
    assert_eq!(
        ok.bool_field("o"),
        Some(true),
        "owner root_password_set: {ok:?}"
    );

    let saved_hash = std::fs::read_to_string(&hash_path).unwrap();
    let saved_hash = saved_hash.trim();
    assert!(
        saved_hash.starts_with("$6$"),
        "expected SHA-512 crypt hash: {saved_hash}"
    );
    let rt_meta = std::fs::metadata(&rt_path).unwrap();
    assert_eq!(
        rt_meta.ino(),
        original_ino,
        "runtime shadow inode must be preserved"
    );
    assert_eq!(rt_meta.mode() & 0o777, 0o600);
    let rt_body = std::fs::read_to_string(&rt_path).unwrap();
    assert!(rt_body.contains(&format!("root:{saved_hash}:0:0:99999:7:::")));
    assert!(rt_body.contains("daemon:!:0:0:99999:7:::"));

    // Disconnect owner, connect guest on share path, and verify guest is rejected with E_DENIED.
    link_event(
        &mut svc,
        &mut bus.client,
        &mut link,
        &[LINK_EV_DISCONNECTED],
    );
    link.parts.clear();
    link.last_idx.clear();
    let hello = share_session(&mut svc, &mut bus.client, &mut link, 247);
    let redeemed = redeem(
        &mut svc,
        &mut bus.client,
        &mut link,
        20,
        &hello,
        &id,
        &secret,
    );
    assert_eq!(redeemed.bool_field("o"), Some(true), "redeem: {redeemed:?}");

    let denied = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_SYSTEM_ROOT_PASSWORD_SET,
        21,
        ble_cbor::map([("password", Value::Text("guest-takeover".into()))]),
    );
    assert_eq!(
        denied.u64_field("e"),
        Some(E_DENIED as u64),
        "guest must be rejected: {denied:?}"
    );
    // Persisted hash must be unchanged after guest rejection.
    assert_eq!(
        std::fs::read_to_string(&hash_path).unwrap().trim(),
        saved_hash
    );
}

#[test]
fn control_guest_is_denied_service_mode_and_time_set() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let (mut bus, mut svc, mut link) = start_service("control-guest-denied-manage-sys");
    let clock_calls = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&clock_calls);
    svc.set_clock_setter(move |epoch| {
        sink.borrow_mut().push(epoch);
        Ok(())
    });

    owner_session(&mut svc, &mut bus.client, &mut link);
    let created = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_ACCESS_GRANT_CREATE,
        10,
        ble_cbor::map([
            ("scope", Value::U64((SCOPE_RIDE | SCOPE_CONTROL) as u64)),
            ("ttl_s", Value::U64(600)),
            ("label", Value::Text("control-guest".into())),
        ]),
    );
    assert_eq!(created.bool_field("o"), Some(true), "{created:?}");
    let p = payload(&created);
    let id = p.bytes_field("id").unwrap().to_vec();
    let secret = p.bytes_field("secret").unwrap().to_vec();

    link_event(
        &mut svc,
        &mut bus.client,
        &mut link,
        &[LINK_EV_DISCONNECTED],
    );
    link.parts.clear();
    link.last_idx.clear();

    let hello = share_session(&mut svc, &mut bus.client, &mut link, 247);
    let redeemed = redeem(
        &mut svc,
        &mut bus.client,
        &mut link,
        20,
        &hello,
        &id,
        &secret,
    );
    assert_eq!(redeemed.bool_field("o"), Some(true), "redeem: {redeemed:?}");

    let service_mode = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_SYSTEM_SERVICE_MODE,
        21,
        ble_cbor::map([("enabled", Value::Bool(true))]),
    );
    assert_eq!(
        service_mode.u64_field("e"),
        Some(E_DENIED as u64),
        "CONTROL guest must be denied system.service_mode: {service_mode:?}"
    );

    let time_set = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_SYSTEM_TIME_SET,
        22,
        ble_cbor::map([("epoch_ms", Value::U64(1_780_000_000_000))]),
    );
    assert_eq!(
        time_set.u64_field("e"),
        Some(E_DENIED as u64),
        "CONTROL guest must be denied system.time_set: {time_set:?}"
    );
    assert!(
        clock_calls.borrow().is_empty(),
        "denied system.time_set must not invoke clock_setter"
    );
}

#[test]
fn owner_time_set_allows_cold_boot_1970_and_rejects_backward_and_implausible_jumps() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let epoch = Arc::new(AtomicI64::new(0)); // 1970-01-01 cold boot
    let (mut bus, mut svc, mut link) = start_service("owner-time-set-bounds");
    let clock_read = Arc::clone(&epoch);
    svc.set_epoch_source(move || clock_read.load(Ordering::Relaxed));

    let clock_calls = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&clock_calls);
    let clock_write = Arc::clone(&epoch);
    svc.set_clock_setter(move |new_epoch| {
        sink.borrow_mut().push(new_epoch);
        clock_write.store(new_epoch, Ordering::Relaxed);
        Ok(())
    });

    owner_session(&mut svc, &mut bus.client, &mut link);

    // 1. Cold boot 1970 -> 2026 succeeds, updates wall clock, and publishes clock sync.
    let target_2026: i64 = 1_780_000_000;
    let cold_boot = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_SYSTEM_TIME_SET,
        10,
        ble_cbor::map([("epoch_ms", Value::U64((target_2026 as u64) * 1_000))]),
    );
    assert_eq!(
        cold_boot.bool_field("o"),
        Some(true),
        "cold-boot 1970->2026 time_set must succeed: {cold_boot:?}"
    );
    assert_eq!(*clock_calls.borrow(), vec![target_2026]);
    let clock_state = bus
        .client
        .state_get(scootie_bus::state_keys_capnp::StateKey::Clock)
        .unwrap();
    assert_eq!(
        clock_state.get("source").map(|v| v.to_string()).as_deref(),
        Some("ble")
    );

    // 2. Small backward owner corrections (up to MAX_BACKWARD_CORRECTION_S = 3600 s)
    //    succeed so minor phone/RTC skew can be corrected.
    let small_back_epoch = target_2026 - 60;
    let small_backward = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_SYSTEM_TIME_SET,
        11,
        ble_cbor::map([("epoch_ms", Value::U64((small_back_epoch as u64) * 1_000))]),
    );
    assert_eq!(
        small_backward.bool_field("o"),
        Some(true),
        "small backward correction (-60s) must succeed: {small_backward:?}"
    );
    assert_eq!(*clock_calls.borrow(), vec![target_2026, small_back_epoch]);

    // 3. Large backward rollbacks (> 1 hour) and timestamps below RTC_PLAUSIBLE_FROM
    //    or beyond 5-year holdover are rejected BEFORE clock_setter.
    for (req_id, bad_epoch) in [
        (12u32, small_back_epoch - 7_200),
        (13u32, RTC_PLAUSIBLE_FROM - 1),
        (14u32, small_back_epoch + 6 * 366 * 86_400),
    ] {
        let resp = rpc(
            &mut svc,
            &mut bus.client,
            &mut link,
            PATH_OWNER,
            M_SYSTEM_TIME_SET,
            req_id,
            ble_cbor::map([("epoch_ms", Value::U64((bad_epoch as u64) * 1_000))]),
        );
        assert_eq!(
            resp.u64_field("e"),
            Some(E_INVALID as u64),
            "implausible or large rollback epoch {bad_epoch} must be rejected: {resp:?}"
        );
    }
    assert_eq!(
        *clock_calls.borrow(),
        vec![target_2026, small_back_epoch],
        "rejected timestamps must not call clock_setter"
    );

    // 4. Forward plausible adjustment still succeeds.
    let forward_epoch = small_back_epoch + 120;
    let forward = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_SYSTEM_TIME_SET,
        15,
        ble_cbor::map([("epoch_ms", Value::U64((forward_epoch as u64) * 1_000))]),
    );
    assert_eq!(forward.bool_field("o"), Some(true), "{forward:?}");
    assert_eq!(
        *clock_calls.borrow(),
        vec![target_2026, small_back_epoch, forward_epoch]
    );
}

#[test]
fn small_backward_owner_clock_correction_cannot_resurrect_expired_grant() {
    let base_epoch: i64 = 1_780_000_000;
    let epoch = Arc::new(AtomicI64::new(base_epoch));
    let (mut bus, mut svc, mut link) = start_service("owner-small-back-expired-grant");
    let clock_read = Arc::clone(&epoch);
    svc.set_epoch_source(move || clock_read.load(Ordering::Relaxed));
    let clock_write = Arc::clone(&epoch);
    svc.set_clock_setter(move |new_epoch| {
        clock_write.store(new_epoch, Ordering::Relaxed);
        Ok(())
    });

    owner_session(&mut svc, &mut bus.client, &mut link);
    let created = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_ACCESS_GRANT_CREATE,
        2,
        ble_cbor::map([
            ("scope", Value::U64(SCOPE_RIDE as u64)),
            ("ttl_s", Value::U64(10)),
            ("label", Value::Text("short-owner-back".into())),
        ]),
    );
    assert_eq!(created.bool_field("o"), Some(true), "{created:?}");
    let p = payload(&created);
    let id = p.bytes_field("id").unwrap().to_vec();
    let secret = p.bytes_field("secret").unwrap().to_vec();

    // Advance wall clock past the grant's 10 s TTL, then apply an accepted -60 s
    // owner clock correction (taking wall time back below expires_at).
    epoch.store(base_epoch + 30, Ordering::Relaxed);
    let corrected = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_SYSTEM_TIME_SET,
        3,
        ble_cbor::map([("epoch_ms", Value::U64(((base_epoch - 30) as u64) * 1_000))]),
    );
    assert_eq!(
        corrected.bool_field("o"),
        Some(true),
        "owner -60s correction must succeed: {corrected:?}"
    );
    assert_eq!(epoch.load(Ordering::Relaxed), base_epoch - 30);

    // The expired grant must remain expired despite wall time moving before expires_at.
    link_event(
        &mut svc,
        &mut bus.client,
        &mut link,
        &[LINK_EV_DISCONNECTED],
    );
    link.parts.clear();
    link.last_idx.clear();
    let hello = share_session(&mut svc, &mut bus.client, &mut link, 247);
    let attempt = redeem(
        &mut svc,
        &mut bus.client,
        &mut link,
        4,
        &hello,
        &id,
        &secret,
    );
    assert_eq!(
        attempt.u64_field("e"),
        Some(E_EXPIRED as u64),
        "expired grant must stay expired after a small backward owner clock correction: {attempt:?}"
    );
}

#[test]
fn share_path_guests_are_denied_cloud_settings_via_rpc() {
    let (mut bus, mut svc, mut link) = start_service("settings-rbac-cloud-share-all");
    bus.seed_settings();
    owner_session(&mut svc, &mut bus.client, &mut link);

    for scopes in [SCOPE_RIDE | SCOPE_CONTROL, SCOPE_ALL] {
        {
            let session = svc.session_mut();
            session.path = PATH_SHARE;
            session.role = scootie_bluetooth::mux::Role::Guest;
            session.scopes = scopes;
            session.grant = None;
        }
        for (idx, (key, value)) in [
            ("cloud.enabled", "true"),
            ("cloud.identifier", "VEHICLE-2"),
            ("cloud.server-url", "wss://evil.example/ws"),
            ("cloud.token", "stolen"),
        ]
        .into_iter()
        .enumerate()
        {
            let resp = rpc(
                &mut svc,
                &mut bus.client,
                &mut link,
                PATH_SHARE,
                M_SETTINGS_SET,
                10 + idx as u32,
                ble_cbor::map([
                    ("key", Value::Text(key.into())),
                    ("value", Value::Text(value.into())),
                ]),
            );
            assert_eq!(
                resp.u64_field("e"),
                Some(E_DENIED as u64),
                "share scopes {scopes:#x} must not write {key}: {resp:?}"
            );
            peer_ack_on(&mut svc, &mut bus.client, &mut link, PATH_SHARE);
        }
        for (idx, key) in [
            "cloud.enabled",
            "cloud.identifier",
            "cloud.server-url",
            "cloud.token",
        ]
        .into_iter()
        .enumerate()
        {
            let resp = rpc(
                &mut svc,
                &mut bus.client,
                &mut link,
                PATH_SHARE,
                M_SETTINGS_GET,
                20 + idx as u32,
                ble_cbor::map([("keys", Value::Array(vec![Value::Text(key.into())]))]),
            );
            assert_eq!(
                resp.u64_field("e"),
                Some(E_DENIED as u64),
                "share scopes {scopes:#x} must not read {key}: {resp:?}"
            );
            peer_ack_on(&mut svc, &mut bus.client, &mut link, PATH_SHARE);
        }
    }

    // The owner path still manages cloud provisioning.
    {
        let session = svc.session_mut();
        session.path = PATH_OWNER;
        session.role = scootie_bluetooth::mux::Role::Owner;
        session.scopes = SCOPE_ALL;
        session.grant = None;
    }
    let owner_set = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_SETTINGS_SET,
        40,
        ble_cbor::map([
            ("key", Value::Text("cloud.enabled".into())),
            ("value", Value::Text("true".into())),
        ]),
    );
    assert_eq!(
        owner_set.bool_field("o"),
        Some(true),
        "owner must still write cloud.enabled: {owner_set:?}"
    );
}

#[test]
fn ble_grant_create_and_revoke_publish_access_projection() {
    use scootie_bus::state_keys_capnp::StateKey;

    let (mut bus, mut svc, mut link) = start_service("access-projection-ble");
    owner_session(&mut svc, &mut bus.client, &mut link);
    let (id, secret) = create_grant(&mut svc, &mut bus.client, &mut link, 2);
    let id_hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
    let secret_hex: String = secret.iter().map(|b| format!("{b:02x}")).collect();

    let access = bus.client.state_get(StateKey::Access).unwrap();
    let raw = access
        .get(&format!("grant.{id_hex}"))
        .expect("grant projection field")
        .to_string();
    let projected: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(projected["id"], id_hex);
    assert_eq!(projected["label"], "guest");
    assert_eq!(projected["scope"], SCOPE_RIDE as u64);
    assert_eq!(projected["revoked"], false);
    assert!(projected["created_at"].as_u64().unwrap() > 0);
    assert!(projected["expires_at"].as_u64().unwrap() > projected["created_at"].as_u64().unwrap());
    assert!(
        !raw.contains("secret"),
        "projection must contain no secrets: {raw}"
    );
    assert!(!raw.contains(&secret_hex));

    let revoked = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_ACCESS_GRANT_REVOKE,
        3,
        ble_cbor::map([("id", Value::Text(id_hex.clone()))]),
    );
    assert_eq!(revoked.bool_field("o"), Some(true), "{revoked:?}");
    let access = bus.client.state_get(StateKey::Access).unwrap();
    let raw = access
        .get(&format!("grant.{id_hex}"))
        .expect("revoked grant projection field")
        .to_string();
    let projected: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(projected["revoked"], true);
}

#[test]
fn wall_clock_rollback_cannot_resurrect_expiring_share_grant() {
    let base_epoch: i64 = 1_780_000_000;
    let epoch = Arc::new(AtomicI64::new(base_epoch));
    let (mut bus, mut svc, mut link) = start_service("grant-clock-rollback");
    let clock = Arc::clone(&epoch);
    svc.set_epoch_source(move || clock.load(Ordering::Relaxed));

    owner_session(&mut svc, &mut bus.client, &mut link);
    let created = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_ACCESS_GRANT_CREATE,
        2,
        ble_cbor::map([
            ("scope", Value::U64(SCOPE_RIDE as u64)),
            ("ttl_s", Value::U64(10)),
            ("label", Value::Text("short-rollback".into())),
        ]),
    );
    assert_eq!(created.bool_field("o"), Some(true), "{created:?}");
    let p = payload(&created);
    let id = p.bytes_field("id").unwrap().to_vec();
    let secret = p.bytes_field("secret").unwrap().to_vec();

    let hello = share_session(&mut svc, &mut bus.client, &mut link, 247);
    let redeemed = redeem(
        &mut svc,
        &mut bus.client,
        &mut link,
        3,
        &hello,
        &id,
        &secret,
    );
    assert_eq!(redeemed.bool_field("o"), Some(true), "{redeemed:?}");

    // Roll the wall clock backwards by 10,000 s while monotonic `now_ms` advances
    // past the 10 s TTL (staying inside the 15 s tunnel silence timeout).
    epoch.store(base_epoch - 10_000, Ordering::Relaxed);
    let later_ms = svc.now_ms() + 10_500;
    svc.advance_to(later_ms, &mut bus.client, &mut link);

    let expired = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_VEHICLE_UNLOCK,
        4,
        ble_cbor::map([]),
    );
    assert_eq!(
        expired.u64_field("e"),
        Some(E_EXPIRED as u64),
        "rolled-back wall clock must not extend an expired grant: {expired:?}"
    );
    assert!(events(&link).iter().any(|e| e == "session.revoked"));

    // Reconnecting and attempting to re-redeem the same grant while wall time is
    // still rolled back must also fail with E_EXPIRED.
    link_event(
        &mut svc,
        &mut bus.client,
        &mut link,
        &[LINK_EV_DISCONNECTED],
    );
    link.parts.clear();
    link.last_idx.clear();
    let hello2 = share_session(&mut svc, &mut bus.client, &mut link, 247);
    let re_redeem = redeem(
        &mut svc,
        &mut bus.client,
        &mut link,
        5,
        &hello2,
        &id,
        &secret,
    );
    assert_eq!(
        re_redeem.u64_field("e"),
        Some(E_EXPIRED as u64),
        "rolled-back wall clock must not allow re-redeeming an expired grant: {re_redeem:?}"
    );
}

#[test]
fn history_methods_are_manage_only_and_convert_telemetry_rpc() {
    let (mut bus, mut svc, mut link) = start_service("history-rpc");
    owner_session(&mut svc, &mut bus.client, &mut link);

    // Without a telemetry handler the broker error must surface as e=6.
    let unavailable = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_HISTORY_STATUS,
        1,
        ble_cbor::map([]),
    );
    assert_eq!(unavailable.bool_field("o"), Some(false));
    assert_eq!(
        unavailable.u64_field("e"),
        Some(E_UNAVAILABLE as u64),
        "{unavailable:?}"
    );

    let mut handler =
        scootie_bus::client::Client::connect(&bus.dir.join("bus.sock")).expect("handler bus");
    for method in [
        "history.status",
        "history.read",
        "history.ack",
        "history.flush",
    ] {
        handler.rpc_register(method).expect("register handler");
    }
    let handle = std::thread::spawn(move || {
        let mut seen = Vec::new();
        for _ in 0..4 {
            let invoke = handler.next_invoke().expect("invoke");
            match invoke.method.as_str() {
                "history.status" => {
                    assert!(invoke.payload.is_empty());
                    let mut reply = Vec::new();
                    reply.extend_from_slice(&7u64.to_le_bytes());
                    reply.extend_from_slice(&9u64.to_le_bytes());
                    reply.extend_from_slice(&1u64.to_le_bytes());
                    reply.extend_from_slice(&8u64.to_le_bytes());
                    handler.rpc_reply(invoke.call_id, &reply, "").unwrap();
                }
                "history.read" => {
                    assert_eq!(invoke.payload.len(), 10);
                    let cursor = u64::from_le_bytes(invoke.payload[0..8].try_into().unwrap());
                    let limit = u16::from_le_bytes(invoke.payload[8..10].try_into().unwrap());
                    assert_eq!((cursor, limit), (5, 28));
                    let mut reply = Vec::with_capacity(33 + 55);
                    reply.push(1); // gap
                    reply.extend_from_slice(&2u64.to_le_bytes());
                    reply.extend_from_slice(&3u64.to_le_bytes());
                    reply.extend_from_slice(&10u64.to_le_bytes());
                    reply.extend_from_slice(&2u64.to_le_bytes());
                    reply.extend_from_slice(&[0x5a; 55]);
                    handler.rpc_reply(invoke.call_id, &reply, "").unwrap();
                }
                "history.ack" => {
                    assert_eq!(invoke.payload, 3u64.to_le_bytes());
                    handler.rpc_reply(invoke.call_id, &[], "").unwrap();
                }
                "history.flush" => {
                    assert!(invoke.payload.is_empty());
                    handler.rpc_reply(invoke.call_id, &[], "").unwrap();
                }
                other => panic!("unexpected method {other}"),
            }
            seen.push(invoke.method);
        }
        seen
    });

    let status = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_HISTORY_STATUS,
        2,
        ble_cbor::map([]),
    );
    assert_eq!(status.bool_field("o"), Some(true), "{status:?}");
    let p = payload(&status);
    assert_eq!(p.u64_field("oldest"), Some(7));
    assert_eq!(p.u64_field("head"), Some(9));
    assert_eq!(p.u64_field("cloud_ack"), Some(1));
    assert_eq!(p.u64_field("phone_ack"), Some(8));

    let read = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_HISTORY_READ,
        3,
        ble_cbor::map([("cursor", Value::U64(5)), ("limit", Value::U64(28))]),
    );
    assert_eq!(read.bool_field("o"), Some(true), "{read:?}");
    let p = payload(&read);
    assert_eq!(p.bool_field("gap"), Some(true));
    assert_eq!(p.u64_field("cursor"), Some(2));
    assert_eq!(p.u64_field("next"), Some(3));
    assert_eq!(p.u64_field("head"), Some(10));
    assert_eq!(p.u64_field("oldest"), Some(2));
    assert_eq!(p.bytes_field("records"), Some(&[0x5a; 55][..]));

    let ack = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_HISTORY_ACK,
        4,
        ble_cbor::map([("cursor", Value::U64(3))]),
    );
    assert_eq!(ack.bool_field("o"), Some(true), "{ack:?}");
    assert_eq!(payload(&ack), &ble_cbor::map([]));

    let flush = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_HISTORY_FLUSH,
        5,
        ble_cbor::map([]),
    );
    assert_eq!(flush.bool_field("o"), Some(true), "{flush:?}");
    assert_eq!(payload(&flush), &ble_cbor::map([]));

    let invalid = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_HISTORY_READ,
        6,
        ble_cbor::map([("cursor", Value::U64(0)), ("limit", Value::U64(29))]),
    );
    assert_eq!(invalid.u64_field("e"), Some(E_INVALID as u64));

    let seen = handle.join().unwrap();
    assert_eq!(
        seen,
        vec![
            "history.status".to_string(),
            "history.read".to_string(),
            "history.ack".to_string(),
            "history.flush".to_string()
        ]
    );

    // A guest grant carries only RIDE/CONTROL; history is MANAGE-only.
    let (id, secret) = create_grant(&mut svc, &mut bus.client, &mut link, 7);
    let hello = share_session(&mut svc, &mut bus.client, &mut link, 247);
    let redeemed = redeem(
        &mut svc,
        &mut bus.client,
        &mut link,
        8,
        &hello,
        &id,
        &secret,
    );
    assert_eq!(redeemed.bool_field("o"), Some(true), "{redeemed:?}");
    let denied = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_SHARE,
        M_HISTORY_READ,
        9,
        ble_cbor::map([("cursor", Value::U64(0)), ("limit", Value::U64(28))]),
    );
    assert_eq!(denied.bool_field("o"), Some(false));
    assert_eq!(
        denied.u64_field("e"),
        Some(E_DENIED as u64),
        "guest must not call history: {denied:?}"
    );
}
