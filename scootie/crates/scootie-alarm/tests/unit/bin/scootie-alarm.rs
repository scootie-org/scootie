use super::*;

#[test]
fn an_idle_loop_sleeps_at_least_500_ms() {
    // Nothing armed: sleep up to the 500 ms idle cap.
    assert_eq!(sleep_budget(None, 1_000, IDLE_CAP_MS), 500);
    assert_eq!(sleep_budget(Some(60_000), 1_000, IDLE_CAP_MS), 500);
    // Horn/blink/suspend-hold timers still fire on time.
    assert_eq!(sleep_budget(Some(1_250), 1_000, IDLE_CAP_MS), 250);
    assert_eq!(sleep_budget(Some(900), 1_000, IDLE_CAP_MS), 1);
}

fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

#[test]
fn socket_parsing_uses_shared_args_parser() {
    assert_eq!(
        parse_socket_only(&argv(&["scootie-alarm"]), "scootie-alarm", None, USAGE),
        ParseOutcome::Parsed(scootie_bus::DEFAULT_SOCKET.to_string())
    );
    assert_eq!(
        parse_socket_only(
            &argv(&["scootie-alarm", "--socket", "/tmp/a.sock"]),
            "scootie-alarm",
            None,
            USAGE
        ),
        ParseOutcome::Parsed("/tmp/a.sock".to_string())
    );
    assert_eq!(
        parse_socket_only(
            &argv(&["scootie-alarm", "--socket=/tmp/b.sock"]),
            "scootie-alarm",
            None,
            USAGE
        ),
        ParseOutcome::Parsed("/tmp/b.sock".to_string())
    );
    assert_eq!(
        parse_socket_only(
            &argv(&["scootie-alarm", "--help"]),
            "scootie-alarm",
            None,
            USAGE
        ),
        ParseOutcome::Help
    );
    assert!(matches!(
        parse_socket_only(
            &argv(&["scootie-alarm", "--socket"]),
            "scootie-alarm",
            None,
            USAGE
        ),
        ParseOutcome::Error(_)
    ));
    assert!(matches!(
        parse_socket_only(
            &argv(&["scootie-alarm", "--unknown"]),
            "scootie-alarm",
            None,
            USAGE
        ),
        ParseOutcome::Error(_)
    ));
}

#[test]
fn live_bus_mirrors_watched_state_and_drives_service_without_polling() {
    use crate::bus::{live_bus_builder, SET_POWER_INHIBITS};
    use scootie_bus::broker::{bind, serve, Broker, Val};
    use scootie_bus::client::Client;
    use scootie_bus::settings::Schema;
    use scootie_bus::state_keys_capnp::StateKey;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-alarm-live-bus-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let broker = Broker::new(Schema::load(), dir.join("settings.toml"));
    broker.seed_settings().unwrap();
    let listener = bind(&socket).unwrap();
    let broker = Arc::new(broker);
    std::thread::spawn(move || {
        let _ = serve(broker, listener);
    });

    let mut peer = Client::connect(&socket).expect("peer connect");
    peer.state_push(
        StateKey::Settings,
        &[("alarm.enabled".into(), Val::Text("true".into()))],
    )
    .unwrap();

    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    let mut live = live_bus_builder()
        .wake(Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        }))
        .connect(&socket)
        .expect("live connect");
    assert!(live.mirror().is_connected());

    let mut svc = Service::new(ServiceConfig::default());
    svc.start(&mut live, 0, 1_700_000_000_000).unwrap();

    let gen0 = live.generation();
    peer.state_push(
        StateKey::Vehicle,
        &[("state".into(), Val::Text("stand-by".into()))],
    )
    .unwrap();
    let gen1 = live.wait_change(gen0, Duration::from_secs(2));
    assert_ne!(gen1, gen0, "mirror must receive pushed vehicle delta");
    assert!(wakes.load(Ordering::SeqCst) > 0);

    svc.pump(&mut live);
    let status = peer
        .state_get(StateKey::Alarm)
        .unwrap()
        .get("status")
        .map(ToString::to_string);
    assert_eq!(status.as_deref(), Some("delay-armed"));

    // Mirror tracks `SET_POWER_INHIBITS` too.
    let gen2 = live.generation();
    let _ = live.wait_change(gen2, Duration::from_millis(200));
    let members = live.set_all(SET_POWER_INHIBITS).unwrap();
    assert!(
        members.iter().any(|m| m == crate::bus::INHIBIT_ALARM),
        "expected alarm inhibitor in mirrored set, got {members:?}"
    );

    live.stop();
    assert!(live.state_get(StateKey::Vehicle).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn topic_reader_reconnects_after_broker_restart_and_delivers_motion_interrupt() {
    use scootie_bus::broker::{bind, serve_listeners, Broker};
    use scootie_bus::client::{Client, Inbound, Notification};
    use scootie_bus::settings::Schema;
    use std::sync::Arc;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-alarm-reader-reconnect-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");

    // Start broker #1.
    let broker1 = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
    broker1.seed_settings().unwrap();
    let listener1 = bind(&socket).unwrap();
    let stop1 = StopHandle::new().unwrap();
    let stop1_srv = stop1.clone();
    let srv1 = thread::spawn(move || {
        let _ = serve_listeners(broker1, Some(listener1), None, stop1_srv);
    });

    let mut initial = Client::connect(&socket).expect("initial reader connect");
    subscribe_topics(&mut initial, &HashMap::new()).expect("initial subscribe");

    let wake = WakePipe::new().unwrap();
    let reader_stop = StopHandle::new().unwrap();
    let (tx, rx) = mpsc::channel();
    let handle = spawn_topic_reader(
        socket.clone(),
        initial,
        tx,
        wake.wake_callback(),
        reader_stop.clone(),
    );

    // Deliver one event on broker #1 to confirm initial subscription works.
    let mut pub1 = Client::connect(&socket).expect("pub1 connect");
    let payload1 = br#"{"type":"edge","engine":"any","timestamp":1000}"#;
    pub1.topic_publish(T_INTERRUPT, payload1, 32).unwrap();
    match rx.recv_timeout(Duration::from_secs(2)) {
        Ok(Inbound::Notification(Notification::TopicEntry { topic, payload, .. })) => {
            assert_eq!(topic, T_INTERRUPT);
            assert_eq!(payload, payload1);
        }
        other => panic!("expected first motion:interrupt notification, got {other:?}"),
    }

    // Stop broker #1 to force a disconnect on the reader thread.
    drop(pub1);
    stop1.stop();
    srv1.join().expect("broker #1 exit");

    // Start broker #2 on the same socket path.
    let broker2 = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
    broker2.seed_settings().unwrap();
    let listener2 = bind(&socket).unwrap();
    let stop2 = StopHandle::new().unwrap();
    let stop2_srv = stop2.clone();
    let srv2 = thread::spawn(move || {
        let _ = serve_listeners(broker2, Some(listener2), None, stop2_srv);
    });

    // Wait until the reader reconnects and re-subscribes, then confirm a new
    // `motion:interrupt` is delivered.
    let mut pub2 = Client::connect(&socket).expect("pub2 connect");
    let payload2 = br#"{"type":"edge","engine":"any","timestamp":2000}"#;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut delivered = false;
    while Instant::now() < deadline {
        pub2.topic_publish(T_INTERRUPT, payload2, 32).unwrap();
        if let Ok(Inbound::Notification(Notification::TopicEntry { topic, payload, .. })) =
            rx.recv_timeout(Duration::from_millis(100))
        {
            if topic == T_INTERRUPT && payload == payload2 {
                delivered = true;
                break;
            }
        }
    }
    assert!(
        delivered,
        "topic reader must reconnect, re-subscribe, and deliver motion:interrupt after broker restart"
    );

    // Shut down reader thread cleanly and assert join completes promptly.
    reader_stop.stop();
    let join_start = Instant::now();
    handle.join().expect("reader thread join");
    assert!(
        join_start.elapsed() < Duration::from_secs(2),
        "reader thread must exit promptly on stop"
    );

    drop(pub2);
    stop2.stop();
    srv2.join().expect("broker #2 exit");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn topic_reader_reconnect_does_not_replay_seen_entries() {
    use scootie_bus::broker::{bind, serve_listeners, Broker};
    use scootie_bus::client::{Client, Inbound, Notification};
    use scootie_bus::settings::Schema;
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-alarm-no-replay-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let real_sock = dir.join("real.sock");
    let proxy_sock = dir.join("proxy.sock");

    let broker = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
    broker.seed_settings().unwrap();
    let listener = bind(&real_sock).unwrap();
    let broker_stop = StopHandle::new().unwrap();
    let broker_stop_srv = broker_stop.clone();
    let srv = thread::spawn(move || {
        let _ = serve_listeners(broker, Some(listener), None, broker_stop_srv);
    });

    // Publish a historical entry BEFORE the reader connects.
    let mut publisher = Client::connect(&real_sock).expect("publisher connect");
    let stale_payload = br#"{"type":"edge","engine":"any","timestamp":500}"#;
    publisher
        .topic_publish(T_INTERRUPT, stale_payload, 32)
        .unwrap();

    // Proxy listener forwards connections to `real_sock`, and drops connection #1
    // once `drop_first` is raised so the reader reconnects to the SAME broker.
    let proxy_listener = UnixListener::bind(&proxy_sock).expect("bind proxy");
    let drop_first = Arc::new(AtomicBool::new(false));
    let proxy_done = Arc::new(AtomicBool::new(false));
    let drop_first_srv = Arc::clone(&drop_first);
    let proxy_done_srv = Arc::clone(&proxy_done);
    let real_sock_proxy = real_sock.clone();
    let proxy_thread = thread::spawn(move || {
        proxy_listener
            .set_nonblocking(true)
            .expect("proxy nonblocking");
        let mut conn_num = 0usize;
        let mut workers = Vec::new();
        while !proxy_done_srv.load(Ordering::SeqCst) {
            let Ok((client_stream, _)) = proxy_listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            conn_num += 1;
            let upstream = UnixStream::connect(&real_sock_proxy).expect("proxy upstream");
            let kill_flag = if conn_num == 1 {
                Some(Arc::clone(&drop_first_srv))
            } else {
                None
            };
            let done_flag = Arc::clone(&proxy_done_srv);
            let c_in = client_stream.try_clone().unwrap();
            let u_out = upstream.try_clone().unwrap();
            let u_in = upstream;
            let c_out = client_stream;
            let pump = |mut r: UnixStream,
                        mut w: UnixStream,
                        kill: Option<Arc<AtomicBool>>,
                        done: Arc<AtomicBool>| {
                let _ = r.set_read_timeout(Some(Duration::from_millis(20)));
                let mut buf = [0u8; 4096];
                loop {
                    if done.load(Ordering::SeqCst)
                        || kill.as_ref().is_some_and(|k| k.load(Ordering::SeqCst))
                    {
                        let _ = r.shutdown(std::net::Shutdown::Both);
                        let _ = w.shutdown(std::net::Shutdown::Both);
                        break;
                    }
                    match r.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if w.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) => {}
                        Err(_) => break,
                    }
                }
            };
            let k1 = kill_flag.clone();
            let d1 = Arc::clone(&done_flag);
            workers.push(thread::spawn(move || pump(c_in, u_out, k1, d1)));
            workers.push(thread::spawn(move || {
                pump(u_in, c_out, kill_flag, done_flag)
            }));
        }
        for w in workers {
            let _ = w.join();
        }
    });

    let mut initial = Client::connect(&proxy_sock).expect("initial reader connect");
    subscribe_topics(&mut initial, &HashMap::new()).expect("initial subscribe");

    let wake = WakePipe::new().unwrap();
    let reader_stop = StopHandle::new().unwrap();
    let (tx, rx) = mpsc::channel();
    let handle = spawn_topic_reader(
        proxy_sock.clone(),
        initial,
        tx,
        wake.wake_callback(),
        reader_stop.clone(),
    );

    // Live entry #1 arrives without replaying `stale_payload`.
    let payload1 = br#"{"type":"edge","engine":"any","timestamp":1000}"#;
    publisher.topic_publish(T_INTERRUPT, payload1, 32).unwrap();
    match rx.recv_timeout(Duration::from_secs(2)) {
        Ok(Inbound::Notification(Notification::TopicEntry { topic, payload, .. })) => {
            assert_eq!(topic, T_INTERRUPT);
            assert_eq!(
                payload, payload1,
                "historical entry before initial subscribe must not replay"
            );
        }
        other => panic!("expected payload1, got {other:?}"),
    }

    // Drop connection #1 and publish entry #2 on the same broker.
    drop_first.store(true, Ordering::SeqCst);
    thread::sleep(Duration::from_millis(40));
    let payload2 = br#"{"type":"edge","engine":"any","timestamp":2000}"#;
    publisher.topic_publish(T_INTERRUPT, payload2, 32).unwrap();

    // After reconnect, only payload2 arrives; stale_payload and payload1 must not replay.
    match rx.recv_timeout(Duration::from_secs(2)) {
        Ok(Inbound::Notification(Notification::TopicEntry { topic, payload, .. })) => {
            assert_eq!(topic, T_INTERRUPT);
            assert_eq!(
                payload, payload2,
                "previously seen topic entries must not replay on reconnect"
            );
        }
        other => panic!("expected payload2 after reconnect, got {other:?}"),
    }
    assert!(
        rx.recv_timeout(Duration::from_millis(150)).is_err(),
        "no extra replayed entries expected"
    );

    reader_stop.stop();
    handle.join().expect("reader thread join");
    proxy_done.store(true, Ordering::SeqCst);
    proxy_thread.join().expect("proxy thread join");
    drop(publisher);
    broker_stop.stop();
    srv.join().expect("broker exit");
    let _ = std::fs::remove_dir_all(&dir);
}
