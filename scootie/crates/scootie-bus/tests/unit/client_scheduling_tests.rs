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
    assert_eq!(
        client
            .read_frame(Instant::now() + Duration::from_secs(1))
            .unwrap_err(),
        BusError::WorkBudgetExhausted
    );
    assert_eq!(client.receive_bytes, initial);
    client.set_work_deadline(None);
    client.receive_deadline = Some(Instant::now() - Duration::from_millis(1));
    assert_eq!(
        client
            .read_frame(Instant::now() + Duration::from_secs(1))
            .unwrap_err(),
        BusError::Timeout
    );
    assert_eq!(client.receive_bytes, initial);
}

#[test]
fn idle_subscription_read_returns_bus_error_idle_without_disconnecting() {
    let (mut client, _peer) = client();
    client.set_work_deadline(Some(Instant::now() + Duration::from_millis(20)));
    assert_eq!(client.next_notification().unwrap_err(), BusError::Idle);
    assert_eq!(client.generation(), 1);
    assert!(client.connected);
}

#[test]
fn bus_error_classification_and_display_round_trip() {
    assert!(BusError::Idle.is_idle());
    assert!(!BusError::Idle.is_timeout());
    assert!(BusError::Timeout.is_timeout());
    assert!(!BusError::Timeout.is_work_budget_exhausted());
    assert!(BusError::WorkBudgetExhausted.is_timeout());
    assert!(BusError::WorkBudgetExhausted.is_work_budget_exhausted());

    assert_eq!(
        BusError::from_wire_str(&BusError::Idle.to_string()),
        BusError::Idle
    );
    assert_eq!(
        BusError::from_wire_str(&BusError::Timeout.to_string()),
        BusError::Timeout
    );
    assert_eq!(
        BusError::from_wire_str(&BusError::WorkBudgetExhausted.to_string()),
        BusError::WorkBudgetExhausted
    );
    assert!(matches!(
        BusError::from_wire_str("broker closed the connection"),
        BusError::Disconnected(_)
    ));
    assert!(matches!(
        BusError::from_wire_str("unexpected message while awaiting a notification"),
        BusError::Protocol(_)
    ));
    assert!(matches!(
        BusError::from_wire_str("unknown settings key: foo"),
        BusError::Broker(_)
    ));
    let as_string: String = BusError::Idle.into();
    assert_eq!(as_string, "broker idle");
}

#[test]
fn try_next_notification_returns_none_without_blocking_and_some_immediately_on_arrival() {
    let (mut client, mut peer) = client();

    // Nothing pending -> returns Ok(None) immediately (no blocking wait).
    let started = Instant::now();
    assert_eq!(client.try_next_notification(), Ok(None));
    assert!(
        started.elapsed() < Duration::from_millis(50),
        "try_next_notification blocked for {:?}",
        started.elapsed()
    );

    // Send two notifications back-to-back in a single write burst so the second
    // lands in `receive_bytes` after the first read.
    let frame1 = wire::encode(|e| {
        let mut s = e.init_notify().init_set_change();
        s.set_set("faults");
        s.set_member("a");
        s.set_added(true);
    });
    let frame2 = wire::encode(|e| {
        let mut s = e.init_notify().init_set_change();
        s.set_set("faults");
        s.set_member("b");
        s.set_added(false);
    });
    let mut burst = Vec::with_capacity(frame1.len() + frame2.len());
    burst.extend_from_slice(&frame1);
    burst.extend_from_slice(&frame2);
    peer.write_all(&burst).unwrap();

    assert_eq!(
        client.try_next_notification(),
        Ok(Some(Notification::SetChange {
            set: "faults".into(),
            member: "a".into(),
            added: true,
        }))
    );
    assert_eq!(
        client.try_next_notification(),
        Ok(Some(Notification::SetChange {
            set: "faults".into(),
            member: "b".into(),
            added: false,
        }))
    );
    assert_eq!(client.try_next_notification(), Ok(None));

    // Buffered notification in `queued` is returned immediately.
    client.queued.push(Notification::SetChange {
        set: "buffered".into(),
        member: "m".into(),
        added: true,
    });
    assert_eq!(
        client.try_next_notification(),
        Ok(Some(Notification::SetChange {
            set: "buffered".into(),
            member: "m".into(),
            added: true,
        }))
    );

    // Peer EOF surfaces as Disconnected.
    drop(peer);
    let err = client.try_next_notification().unwrap_err();
    assert!(err.is_disconnected(), "expected Disconnected, got {err:?}");
}
