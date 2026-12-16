//! Bus RPCs `cloud.guest_pass.create` and `cloud.guest_pass.revoke`:
//! creation/revocation, the guest-access code, and the secret-free
//! `StateKey::Access` projection.

mod support;

use std::sync::mpsc;
use std::time::{Duration, Instant};

use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;
use support::*;

fn rpc_while_pumping(
    svc: &mut scootie_bluetooth::Service,
    bus: &mut TestBus,
    link: &mut WireLink,
    method: &str,
    payload: &[u8],
) -> Result<Vec<u8>, String> {
    let socket = bus.dir.join("bus.sock");
    let method = method.to_string();
    let payload = payload.to_vec();
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let mut client = Client::connect(&socket).expect("connect rpc caller");
        let result = client.rpc_call(&method, &payload, 5_000);
        let _ = tx.send(result);
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let result = loop {
        svc.pump(&mut bus.client, link).expect("pump service");
        match rx.try_recv() {
            Ok(result) => break result,
            Err(mpsc::TryRecvError::Empty) => {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for cloud guest pass RPC"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(mpsc::TryRecvError::Disconnected) => panic!("rpc caller thread dropped"),
        }
    };
    handle.join().expect("rpc caller thread");
    result.map_err(|e| e.to_string())
}

fn base64url_nopad(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let bits = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((bits >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((bits >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((bits >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(bits & 0x3f) as usize] as char);
        }
    }
    out
}

fn base64url_decode(text: &str) -> Vec<u8> {
    let value = |c: u8| -> u8 {
        match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            other => panic!("invalid base64url byte {other}"),
        }
    };
    let bytes: Vec<u8> = text.bytes().map(value).collect();
    let mut out = Vec::new();
    for chunk in bytes.chunks(4) {
        let mut bits = 0u32;
        for (i, v) in chunk.iter().enumerate() {
            bits |= (*v as u32) << (18 - 6 * i);
        }
        out.push((bits >> 16) as u8);
        if chunk.len() > 2 {
            out.push((bits >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(bits as u8);
        }
    }
    out
}

#[test]
fn cloud_guest_pass_create_revoke_and_projection() {
    let (mut bus, mut svc, mut link) = start_service("cloud-guest-pass");

    // Empty projection is published at startup.
    let initial = bus.client.state_get(StateKey::Access).unwrap_or_default();
    assert!(
        !initial.keys().any(|k| k.starts_with("grant.")),
        "fresh service must have no grant projection fields"
    );

    let payload = serde_json::to_vec(&serde_json::json!({
        "scope": 2,
        "ttl_s": 600,
        "label": "Guest",
    }))
    .unwrap();
    let reply = rpc_while_pumping(
        &mut svc,
        &mut bus,
        &mut link,
        "cloud.guest_pass.create",
        &payload,
    )
    .expect("cloud.guest_pass.create");
    let reply: serde_json::Value = serde_json::from_slice(&reply).expect("json reply");
    let grant = &reply["grant"];
    let id_hex = grant["id"].as_str().expect("grant id");
    assert_eq!(id_hex.len(), 16);
    assert!(id_hex.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(grant["label"], "Guest");
    assert_eq!(grant["scope"], 2);
    assert_eq!(grant["revoked"], false);
    let created_at = grant["created_at"].as_u64().expect("created_at");
    let expires_at = grant["expires_at"].as_u64().expect("expires_at");
    assert_eq!(expires_at, created_at + 600);

    let code = reply["code"].as_str().expect("guest pass code");
    let parts: Vec<&str> = code.split(':').collect();
    assert_eq!(parts.len(), 6, "unexpected guest code shape: {code}");
    assert_eq!(parts[0], "scootie-access");
    assert_eq!(parts[1], "1");
    let id_bytes = base64url_decode(parts[2]);
    assert_eq!(id_bytes.len(), 8);
    assert_eq!(
        parts[2],
        base64url_nopad(&id_bytes),
        "id must be unpadded base64url"
    );
    let id_hex_from_bytes: String = id_bytes.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(id_hex_from_bytes, id_hex);
    let secret_bytes = base64url_decode(parts[3]);
    assert_eq!(secret_bytes.len(), 32);
    assert!(!parts[3].contains('='), "no padding");
    assert_eq!(parts[4], expires_at.to_string());
    assert_eq!(base64url_decode(parts[5]), b"Guest");

    // The projection carries every grant field but never the secret.
    let access = bus.client.state_get(StateKey::Access).unwrap();
    let raw = access
        .get(&format!("grant.{id_hex}"))
        .expect("grant projection field")
        .to_string();
    let projected: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(projected["id"], id_hex);
    assert_eq!(projected["label"], "Guest");
    assert_eq!(projected["scope"], 2);
    assert_eq!(projected["created_at"], created_at);
    assert_eq!(projected["expires_at"], expires_at);
    assert_eq!(projected["revoked"], false);
    assert!(
        !raw.contains("secret"),
        "projection must omit secrets: {raw}"
    );
    assert!(!raw.contains(parts[3]), "projection must omit secret bytes");

    // Revoke updates the projection to revoked=true and keeps the entry.
    let revoke_payload = serde_json::to_vec(&serde_json::json!({ "id": id_hex })).unwrap();
    let revoke_reply = rpc_while_pumping(
        &mut svc,
        &mut bus,
        &mut link,
        "cloud.guest_pass.revoke",
        &revoke_payload,
    )
    .expect("cloud.guest_pass.revoke");
    assert_eq!(revoke_reply, b"{}");
    let access = bus.client.state_get(StateKey::Access).unwrap();
    let raw = access
        .get(&format!("grant.{id_hex}"))
        .expect("revoked projection field")
        .to_string();
    let projected: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(projected["revoked"], true);

    // Unregistered methods and malformed requests return concise errors.
    let unknown = rpc_while_pumping(
        &mut svc,
        &mut bus,
        &mut link,
        "cloud.guest_pass.unknown",
        b"{}",
    );
    let unknown_error = unknown.expect_err("unregistered method must fail");
    assert!(
        unknown_error.contains("no handler"),
        "broker should reject unregistered method: {unknown_error}"
    );

    for (payload, expected) in [
        (b"not json".to_vec(), "invalid json"),
        (
            serde_json::to_vec(&serde_json::json!({"scope": 0, "ttl_s": 60})).unwrap(),
            "invalid request",
        ),
        (
            serde_json::to_vec(&serde_json::json!({"scope": 2, "ttl_s": 1})).unwrap(),
            "invalid ttl_s",
        ),
    ] {
        let error = rpc_while_pumping(
            &mut svc,
            &mut bus,
            &mut link,
            "cloud.guest_pass.create",
            &payload,
        )
        .expect_err("invalid create must fail");
        assert_eq!(error, expected);
    }

    let missing = rpc_while_pumping(
        &mut svc,
        &mut bus,
        &mut link,
        "cloud.guest_pass.revoke",
        br#"{"id":"0000000000000000"}"#,
    )
    .expect_err("missing grant revoke must fail");
    assert_eq!(missing, "grant not found");
}
