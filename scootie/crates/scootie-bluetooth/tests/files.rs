//! The BULK file path over the tunnel.

mod support;

use sha2::{Digest, Sha256};
use support::*;

use scootie_bluetooth::ble_cbor::{self, Value};
use scootie_bluetooth::bulk;
use scootie_bluetooth::consts::*;

fn sha(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn hello(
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

fn map_fields(pairs: Vec<(&'static str, Value)>) -> Value {
    ble_cbor::map(pairs)
}

#[test]
fn files_upload_publishes_through_bulk_and_resumes() {
    let (mut bus, mut svc, mut link) = start_service("files-upload");
    hello(&mut svc, &mut bus.client, &mut link);
    let data: Vec<u8> = (0..10_000u32).map(|i| (i * 13) as u8).collect();

    let open = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_FILES_OPEN_WRITE,
        2,
        map_fields(vec![
            ("root", Value::Text("inbox".into())),
            ("path", Value::Text("ride.log".into())),
            ("size", Value::U64(data.len() as u64)),
            ("sha256", Value::Bytes(sha(&data).to_vec())),
            ("intent", Value::Text("create".into())),
        ]),
    );
    assert_eq!(open.bool_field("o"), Some(true), "{open:?}");
    let p = open.get("p").unwrap();
    let session = p.u32_field("session").unwrap();
    let chunk = p.u16_field("chunk").unwrap() as usize;
    assert!(chunk >= 4);

    // A torn connection: only the first two chunks are written.
    let first = (chunk * 2).min(data.len());
    for (index, part) in data[..first].chunks(chunk).enumerate() {
        let frame = bulk::encode_data_frame(session, (index * chunk) as u64, part);
        send_message(
            &mut svc,
            &mut bus.client,
            &mut link,
            PATH_OWNER,
            CH_BULK,
            &frame,
        );
    }
    // Drop the part session (a disconnect) but keep the `.part` on disk.
    link_event(
        &mut svc,
        &mut bus.client,
        &mut link,
        &[LINK_EV_DISCONNECTED],
    );
    // A new association restarts both directions' msg_id sequences.
    link.next_msg.clear();
    link.acked.clear();
    hello(&mut svc, &mut bus.client, &mut link);

    let again = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_FILES_OPEN_WRITE,
        3,
        map_fields(vec![
            ("root", Value::Text("inbox".into())),
            ("path", Value::Text("ride.log".into())),
            ("size", Value::U64(data.len() as u64)),
            ("sha256", Value::Bytes(sha(&data).to_vec())),
            ("intent", Value::Text("create".into())),
        ]),
    );
    assert_eq!(again.bool_field("o"), Some(true), "{again:?}");
    let p = again.get("p").unwrap();
    let session = p.u32_field("session").unwrap();
    let offset = p.u64_field("offset").unwrap() as usize;
    assert_eq!(offset % chunk, 0, "resume aligns to a chunk boundary");
    assert_eq!(offset, first, "the torn session's bytes are kept");

    for (index, part) in data[offset..].chunks(chunk).enumerate() {
        let at = offset + index * chunk;
        let frame = bulk::encode_data_frame(session, at as u64, part);
        send_message(
            &mut svc,
            &mut bus.client,
            &mut link,
            PATH_OWNER,
            CH_BULK,
            &frame,
        );
    }
    let close = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_FILES_CLOSE,
        4,
        map_fields(vec![("session", Value::U64(session as u64))]),
    );
    assert_eq!(close.bool_field("o"), Some(true), "{close:?}");
    let path = bus.dir.join("inbox/ride.log");
    assert_eq!(std::fs::read(&path).unwrap(), data);
}

#[test]
fn files_close_rejects_a_sha_mismatch_and_create_refuses_an_existing_path() {
    let (mut bus, mut svc, mut link) = start_service("files-integrity");
    hello(&mut svc, &mut bus.client, &mut link);
    let data = b"hello";

    // A wrong expected digest is refused at close; nothing is published.
    let open = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_FILES_OPEN_WRITE,
        2,
        map_fields(vec![
            ("root", Value::Text("inbox".into())),
            ("path", Value::Text("bad.bin".into())),
            ("size", Value::U64(data.len() as u64)),
            ("sha256", Value::Bytes(vec![0u8; 32])),
            ("intent", Value::Text("create".into())),
        ]),
    );
    let p = open.get("p").unwrap();
    let session = p.u32_field("session").unwrap();
    let frame = bulk::encode_data_frame(session, 0, data);
    send_message(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        CH_BULK,
        &frame,
    );
    let close = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_FILES_CLOSE,
        3,
        map_fields(vec![("session", Value::U64(session as u64))]),
    );
    assert_eq!(close.u64_field("e"), Some(E_INTEGRITY as u64));
    assert!(!bus.dir.join("inbox/bad.bin").exists());

    // `create` over an existing target is a conflict.
    std::fs::write(bus.dir.join("inbox/taken.bin"), b"old").unwrap();
    let conflict = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_FILES_OPEN_WRITE,
        4,
        map_fields(vec![
            ("root", Value::Text("inbox".into())),
            ("path", Value::Text("taken.bin".into())),
            ("size", Value::U64(3)),
            ("sha256", Value::Bytes(sha(b"new").to_vec())),
            ("intent", Value::Text("create".into())),
        ]),
    );
    assert_eq!(conflict.u64_field("e"), Some(E_CONFLICT as u64));
}

#[test]
fn files_listing_pages_32_entries_to_completion() {
    let (mut bus, mut svc, mut link) = start_service("files-list");
    hello(&mut svc, &mut bus.client, &mut link);
    for i in 0..100 {
        std::fs::write(bus.dir.join(format!("inbox/f{i:03}")), b"x").unwrap();
    }
    let mut seen = Vec::new();
    let mut cursor = None;
    let mut request = 5;
    loop {
        let mut fields = vec![
            ("root", Value::Text("inbox".into())),
            ("path", Value::Text(String::new())),
        ];
        if let Some(cursor) = cursor {
            fields.push(("cursor", Value::U64(cursor)));
        }
        let page = rpc(
            &mut svc,
            &mut bus.client,
            &mut link,
            PATH_OWNER,
            M_FILES_LIST,
            request,
            map_fields(fields),
        );
        request += 1;
        assert_eq!(page.bool_field("o"), Some(true), "{page:?}");
        let p = page.get("p").unwrap();
        match p.get("entries") {
            Some(Value::Array(entries)) => {
                assert!(entries.len() <= 32);
                for entry in entries {
                    seen.push(entry.text_field("name").unwrap().to_string());
                }
            }
            _ => panic!("no entries: {p:?}"),
        }
        cursor = p.u64_field("next");
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(seen.len(), 100);
    assert_eq!(seen.first().map(String::as_str), Some("f000"));
    assert_eq!(seen.last().map(String::as_str), Some("f099"));
}

#[test]
fn files_refuse_a_symlink_under_data() {
    let (mut bus, mut svc, mut link) = start_service("files-symlink");
    hello(&mut svc, &mut bus.client, &mut link);
    std::fs::write(bus.dir.join("ble/target"), b"secret").unwrap();
    std::os::unix::fs::symlink(bus.dir.join("ble/target"), bus.dir.join("ble/link")).unwrap();
    let open = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_FILES_OPEN_READ,
        2,
        map_fields(vec![
            ("root", Value::Text("data".into())),
            ("path", Value::Text("link".into())),
        ]),
    );
    assert_eq!(open.u64_field("e"), Some(E_DENIED as u64), "{open:?}");
}

/// Reassemble every complete `CH_BULK` message emitted by the service, in
/// `msg_id` order, returning decoded `(session, offset, bytes)` data frames.
fn bulk_out_frames(link: &WireLink) -> Vec<(u32, u64, Vec<u8>)> {
    use scootie_bluetooth::mux::Fragment;
    use std::collections::BTreeMap;

    let mut parts: BTreeMap<u16, BTreeMap<u16, Vec<u8>>> = BTreeMap::new();
    let mut last: BTreeMap<u16, u16> = BTreeMap::new();
    for payload in link.tunnel_out() {
        let Some((_, raw)) = payload.split_first() else {
            continue;
        };
        let Ok(frag) = Fragment::decode(raw) else {
            continue;
        };
        if frag.channel != CH_BULK {
            continue;
        }
        parts
            .entry(frag.msg_id)
            .or_default()
            .insert(frag.frag_idx, frag.payload);
        if frag.flags & FRAG_LAST != 0 {
            last.insert(frag.msg_id, frag.frag_idx);
        }
    }
    let mut frames = Vec::new();
    for (msg_id, last_idx) in last {
        let Some(map) = parts.get(&msg_id) else {
            continue;
        };
        if !(0..=last_idx).all(|i| map.contains_key(&i)) {
            continue;
        }
        let mut bytes = Vec::new();
        for i in 0..=last_idx {
            bytes.extend_from_slice(&map[&i]);
        }
        let (session, offset, data) =
            bulk::decode_data_frame(&bytes).expect("valid BULK data frame");
        frames.push((session, offset, data.to_vec()));
    }
    frames
}

#[test]
fn files_open_read_streams_chunks_over_bulk_to_eof() {
    let (mut bus, mut svc, mut link) = start_service("files-download");
    hello(&mut svc, &mut bus.client, &mut link);
    let data: Vec<u8> = (0..10_000u32)
        .map(|i| (i.wrapping_mul(31) ^ (i >> 3)) as u8)
        .collect();
    std::fs::write(bus.dir.join("logs/bundle.bin"), &data).unwrap();

    let open = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_FILES_OPEN_READ,
        2,
        map_fields(vec![
            ("root", Value::Text("logs".into())),
            ("path", Value::Text("bundle.bin".into())),
        ]),
    );
    assert_eq!(open.bool_field("o"), Some(true), "{open:?}");
    let p = open.get("p").unwrap();
    let session = p.u32_field("session").unwrap();
    let size = p.u64_field("size").unwrap();
    let expected_sha = p.bytes_field("sha256").unwrap().to_vec();
    let chunk = p.u16_field("chunk").unwrap() as usize;
    assert_eq!(size, data.len() as u64);
    assert_eq!(expected_sha, sha(&data).to_vec());
    assert!(chunk > 0);

    // Drive peer ACKs and credit windows until the full file has streamed.
    for _ in 0..64 {
        peer_ack(&mut svc, &mut bus.client, &mut link);
        svc.pump(&mut bus.client, &mut link).unwrap();
        if !svc.bulk().busy() && svc.mux().queued(CH_BULK) == 0 {
            break;
        }
    }
    svc.advance_to(100, &mut bus.client, &mut link);

    let frames = bulk_out_frames(&link);
    assert!(
        frames.len() >= data.len().div_ceil(chunk),
        "expected multi-chunk stream, got {} frames",
        frames.len()
    );
    let mut received = Vec::new();
    for (sess, offset, bytes) in &frames {
        assert_eq!(*sess, session);
        assert_eq!(*offset, received.len() as u64, "chunks arrive contiguously");
        assert!(bytes.len() <= chunk);
        received.extend_from_slice(bytes);
    }
    assert_eq!(received, data);
    assert_eq!(sha(&received).to_vec(), expected_sha);
    assert!(!svc.bulk().busy(), "read session closed cleanly at EOF");
    assert!(
        !bus.client.set_has("power:inhibits", "ble-files").unwrap(),
        "ble-files inhibitor cleared after EOF"
    );
}

#[test]
fn files_open_read_handles_empty_file_and_abort_mid_stream() {
    let (mut bus, mut svc, mut link) = start_service("files-read-edge");
    hello(&mut svc, &mut bus.client, &mut link);

    // An empty file finishes immediately with zero CH_BULK data frames.
    std::fs::write(bus.dir.join("logs/empty.bin"), b"").unwrap();
    let empty = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_FILES_OPEN_READ,
        2,
        map_fields(vec![
            ("root", Value::Text("logs".into())),
            ("path", Value::Text("empty.bin".into())),
        ]),
    );
    assert_eq!(empty.bool_field("o"), Some(true), "{empty:?}");
    let p = empty.get("p").unwrap();
    assert_eq!(p.u64_field("size"), Some(0));
    assert_eq!(p.bytes_field("sha256"), Some(sha(b"").as_slice()));
    assert!(bulk_out_frames(&link).is_empty());
    assert!(!svc.bulk().busy());

    // Without ACKing CH_BULK, the reader paces to at most 2 chunks ahead and
    // `files.abort` stops the remaining download cleanly.
    let big: Vec<u8> = (0..4_000u32).map(|i| (i & 0xFF) as u8).collect();
    std::fs::write(bus.dir.join("logs/big.bin"), &big).unwrap();
    let req = ble_cbor::map([
        ("m", Value::U64(M_FILES_OPEN_READ as u64)),
        ("i", Value::U64(3)),
        (
            "p",
            map_fields(vec![
                ("root", Value::Text("logs".into())),
                ("path", Value::Text("big.bin".into())),
            ]),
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

    let open_resp = ctrl_responses(&link)
        .into_iter()
        .find(|v| v.u64_field("i") == Some(3))
        .expect("open_read response");
    assert_eq!(open_resp.bool_field("o"), Some(true), "{open_resp:?}");
    let session = open_resp.get("p").unwrap().u32_field("session").unwrap();
    let chunk = open_resp.get("p").unwrap().u16_field("chunk").unwrap() as usize;

    let initial_frames = bulk_out_frames(&link);
    assert!(
        !initial_frames.is_empty() && initial_frames.len() <= 2,
        "reader must pace to at most 2 queued chunks before ACKs, got {}",
        initial_frames.len()
    );
    assert!(svc.bulk().busy(), "download still in progress before abort");

    let abort = rpc(
        &mut svc,
        &mut bus.client,
        &mut link,
        PATH_OWNER,
        M_FILES_ABORT,
        4,
        map_fields(vec![("session", Value::U64(session as u64))]),
    );
    assert_eq!(abort.bool_field("o"), Some(true), "{abort:?}");
    assert!(!svc.bulk().busy(), "abort cleared the active read session");

    let after_abort = bulk_out_frames(&link);
    assert_eq!(
        after_abort.len(),
        initial_frames.len(),
        "no additional chunks may stream after abort"
    );
    let total_bytes: usize = after_abort.iter().map(|(_, _, b)| b.len()).sum();
    assert!(
        total_bytes <= 2 * chunk && total_bytes < big.len(),
        "aborted transfer sent {total_bytes} of {} bytes",
        big.len()
    );
}
