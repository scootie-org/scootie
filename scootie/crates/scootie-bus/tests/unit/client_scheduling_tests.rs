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
fn buffered_complete_frames_obey_expired_receive_deadline() {
    let (mut client, _peer) = client();
    client.receive_bytes = wire::encode(|e| {
        let mut response = e.init_response();
        response.set_id(1);
        response.set_ok(true);
    });
    let initial = client.receive_bytes.clone();
    client.receive_deadline = Some(Instant::now() - Duration::from_millis(1));
    assert_eq!(
        client
            .read_frame_raw(Instant::now() + Duration::from_secs(1))
            .err(),
        Some(BusError::Timeout)
    );
    assert_eq!(client.receive_bytes, initial);
}

#[test]
fn pipelined_frames_clear_receive_deadline_between_frames() {
    let (mut client, mut peer) = client();
    client.set_io_timeout(Duration::from_millis(30));

    let frame1 = wire::encode(|e| {
        let mut s = e.init_notify().init_set_change();
        s.set_set("pipe");
        s.set_member("first");
        s.set_added(true);
    });
    let frame2 = wire::encode(|e| {
        let mut s = e.init_notify().init_set_change();
        s.set_set("pipe");
        s.set_member("second");
        s.set_added(true);
    });
    let mut burst = Vec::with_capacity(frame1.len() + frame2.len());
    burst.extend_from_slice(&frame1);
    burst.extend_from_slice(&frame2);
    peer.write_all(&burst).unwrap();

    // First frame arrives together with frame2 in `receive_bytes`, yet clearing
    // `receive_deadline` must prevent frame2 from inheriting frame1's deadline.
    assert_eq!(
        client.try_next_notification(),
        Ok(Some(Notification::SetChange {
            set: "pipe".into(),
            member: "first".into(),
            added: true,
        }))
    );
    assert!(
        client.receive_deadline.is_none(),
        "receive_deadline must be cleared after draining a complete frame"
    );

    // Wait well past io_timeout (30 ms); frame2 must still read cleanly without
    // a spurious Timeout/disconnect.
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(
        client.try_next_notification(),
        Ok(Some(Notification::SetChange {
            set: "pipe".into(),
            member: "second".into(),
            added: true,
        }))
    );
    assert!(client.connected);
    assert_eq!(client.generation(), 1);
}

#[test]
fn bus_error_classification_and_display() {
    assert!(BusError::Idle.is_idle());
    assert!(!BusError::Idle.is_timeout());
    assert!(BusError::Timeout.is_timeout());
    assert!(!BusError::Timeout.is_disconnected());
    assert!(BusError::Disconnected("eof".into()).is_disconnected());
    assert!(Client::is_timeout(&BusError::Timeout.to_string()));
    assert!(!Client::is_timeout(&BusError::Idle.to_string()));
    let as_string: String = BusError::Idle.into();
    assert_eq!(as_string, "broker idle");
}

#[test]
fn try_next_notification_returns_none_without_blocking_and_some_immediately_on_arrival() {
    let (mut client, mut peer) = client();
    assert!(client.raw_fd().is_some());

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
        e.init_notify().set_queue_ready("scooter:state");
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
        Ok(Some(Notification::QueueReady {
            queue: "scooter:state".into(),
        }))
    );
    assert_eq!(client.try_next_notification(), Ok(None));

    // Buffered notification in `queued` is returned immediately.
    client.queued.push_back((
        Notification::SetChange {
            set: "buffered".into(),
            member: "m".into(),
            added: true,
        },
        FieldGens::new(),
    ));
    assert_eq!(
        client.try_next_notification(),
        Ok(Some(Notification::SetChange {
            set: "buffered".into(),
            member: "m".into(),
            added: true,
        }))
    );

    // Peer EOF surfaces as Disconnected and clears raw_fd().
    drop(peer);
    let err = client.try_next_notification().unwrap_err();
    assert!(err.is_disconnected(), "expected Disconnected, got {err:?}");
    assert!(client.raw_fd().is_none());
}

#[test]
fn try_next_invoke_is_non_blocking_and_buffers_interleaved_notifications() {
    let (mut client, mut peer) = client();

    assert_eq!(client.try_next_invoke(), Ok(None));

    // Interleave a notification ahead of an RpcInvoke in one burst.
    let note = wire::encode(|e| {
        e.init_notify().set_queue_ready("q:notify");
    });
    let inv = wire::encode(|e| {
        let mut r = e.init_request();
        r.set_id(77);
        let mut i = r.init_rpc_invoke();
        i.set_call_id(77);
        i.set_method("motion.prepare-hibernation");
        i.set_payload(b"now");
    });
    let mut burst = Vec::new();
    burst.extend_from_slice(&note);
    burst.extend_from_slice(&inv);
    peer.write_all(&burst).unwrap();

    assert_eq!(
        client.try_next_invoke(),
        Ok(Some(Invoke {
            call_id: 77,
            method: "motion.prepare-hibernation".into(),
            payload: b"now".to_vec(),
        }))
    );
    // The interleaved notification was preserved in `queued`.
    assert_eq!(
        client.try_next_notification(),
        Ok(Some(Notification::QueueReady {
            queue: "q:notify".into(),
        }))
    );
    assert_eq!(client.try_next_invoke(), Ok(None));
}

#[test]
fn queue_receive_zero_deadline_waits_past_io_timeout_without_spurious_disconnect() {
    let (mut client, mut peer) = client();
    client.set_io_timeout(Duration::from_millis(30));

    let responder = std::thread::spawn(move || {
        let req = wire::read(&mut peer).unwrap().unwrap();
        let root = req.get_root::<cap::envelope::Reader>().unwrap();
        let req_id = match root.which().unwrap() {
            cap::envelope::Which::Request(Ok(r)) => {
                let id = r.get_id();
                match r.which().unwrap() {
                    cap::request::Which::QueueReceive(Ok(q)) => {
                        assert_eq!(q.get_deadline_millis(), 0);
                        assert!(!q.get_try_once());
                    }
                    _ => panic!("expected QueueReceive"),
                }
                id
            }
            _ => panic!("expected Request"),
        };
        // Sleep longer than client's 30 ms io_timeout to prove deadline_ms == 0
        // does not apply an artificial client timeout.
        std::thread::sleep(Duration::from_millis(90));
        let reply = wire::encode(|e| {
            let mut r = e.init_response();
            r.set_id(req_id);
            r.set_ok(true);
            r.set_payload(b"delivered-late");
        });
        peer.write_all(&reply).unwrap();
    });

    let got = client.queue_receive("q:wait", 0).unwrap();
    assert_eq!(got, Some(b"delivered-late".to_vec()));
    assert!(client.connected);
    responder.join().unwrap();
}

#[test]
fn poisoned_receive_bytes_and_unexpected_variants_mark_client_failed() {
    let stop = crate::sys::StopHandle::new().unwrap();

    // 1. Corrupt segment count (> 512) in receive_bytes poisons the stream:
    //    all three read helpers must call self.failed() (clearing buffer & connected).
    for mode in 0..3u8 {
        let (mut c, _peer) = client();
        c.receive_bytes = vec![0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        let err = match mode {
            0 => c
                .next_notification_interruptible(stop.raw_fd())
                .unwrap_err(),
            1 => c.try_next_notification().unwrap_err(),
            _ => c.try_next_invoke().unwrap_err(),
        };
        assert!(matches!(err, BusError::Protocol(_)), "mode {mode}: {err:?}");
        assert!(c.raw_fd().is_none(), "mode {mode}: client stayed connected");
        assert!(
            c.receive_bytes.is_empty(),
            "mode {mode}: receive_bytes not cleared"
        );
    }

    // 2. Unexpected Response variant while awaiting Notification must also mark failed.
    for mode in 0..2u8 {
        let (mut c, mut peer) = client();
        let resp = wire::encode(|e| {
            let mut r = e.init_response();
            r.set_id(9);
            r.set_ok(true);
        });
        peer.write_all(&resp).unwrap();
        let err = if mode == 0 {
            c.next_notification_interruptible(stop.raw_fd())
                .unwrap_err()
        } else {
            c.try_next_notification().unwrap_err()
        };
        assert!(matches!(err, BusError::Protocol(_)), "mode {mode}: {err:?}");
        assert!(c.raw_fd().is_none(), "mode {mode}: client stayed connected");
    }
}
