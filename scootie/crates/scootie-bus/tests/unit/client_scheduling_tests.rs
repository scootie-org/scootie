use super::*;
use std::os::unix::net::UnixListener;

fn client() -> (Client, UnixStream) {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let path = std::env::temp_dir().join(format!(
        "bus-slice-unit-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let listener = UnixListener::bind(&path).unwrap();
    let client = Client::connect(&path).unwrap();
    let peer = listener.accept().unwrap().0;
    std::fs::remove_file(path).unwrap();
    (client, peer)
}

#[test]
fn consumed_delayed_expiry_ack_preserves_initial_intent_time() {
    let (mut client, _peer) = client();
    let initial = Instant::now() - Duration::from_millis(80);
    let ttl = 100;
    let ops = vec![Op::Expire(StateKey::Trip, ttl)];
    client.remember_ops(&ops, initial);
    let fingerprint = wire::encode(|e| {
        let mut request = e.init_request();
        request.set_id(0);
        let mut expiry = request.init_state_expire();
        expiry.set_key(StateKey::Trip);
        expiry.set_ttl_millis(ttl);
    });
    client.completed.push_back(CompletedExchange {
        fingerprint,
        purpose: ExchangePurpose::Owned(ops, initial),
        response: Response {
            id: 1,
            ok: true,
            error: String::new(),
            body: Body::Empty,
            generations: BTreeMap::new(),
        },
        expires: Instant::now() + Duration::from_millis(100),
        size: 128,
    });
    client.state_expire(StateKey::Trip, ttl).unwrap();
    assert_eq!(
        client.expiries.get(&(StateKey::Trip as u16)),
        Some(&(initial + Duration::from_millis(ttl))),
        "cached ACK invented a new TTL"
    );
    assert!(client.completed.is_empty());
}

#[test]
fn buffered_complete_frames_still_obey_work_and_frame_deadlines() {
    let (mut client, _peer) = client();
    client.receive_bytes = wire::encode(|e| {
        let mut response = e.init_response();
        response.set_id(1);
        response.set_ok(true);
    });
    let initial = client.receive_bytes.clone();
    client.set_work_deadline(Some(Instant::now()));
    assert!(Client::is_work_budget_exhausted(
        &client
            .read_frame(Instant::now() + Duration::from_secs(1))
            .unwrap_err()
    ));
    assert_eq!(client.receive_bytes, initial);
    client.set_work_deadline(None);
    client.receive_deadline = Some(Instant::now() - Duration::from_millis(1));
    assert!(client
        .read_frame(Instant::now() + Duration::from_secs(1))
        .unwrap_err()
        .contains("timed out"));
    assert_eq!(client.receive_bytes, initial);
}
