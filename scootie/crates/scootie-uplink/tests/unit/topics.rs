use super::*;
use scootie_bus::{
    broker::{bind, serve, Broker},
    settings::Schema,
};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
#[test]
fn dropped_established_session_reconnects_and_resubscribes() {
    use std::net::Shutdown;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::Mutex;
    let dir = std::env::temp_dir().join(format!(
        "uplink-topic-reconnect-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let upstream = dir.join("up.sock");
    let socket = dir.join("proxy.sock");
    let broker = Broker::new(Schema::load(), dir.join("settings.toml"));
    broker.seed_settings().unwrap();
    let listener = bind(&upstream).unwrap();
    std::thread::spawn(move || {
        let _ = serve(Arc::new(broker), listener);
    });
    let proxy = UnixListener::bind(&socket).unwrap();
    let connections = Arc::new(Mutex::new(Vec::<UnixStream>::new()));
    let accepted = Arc::new(AtomicU64::new(0));
    let (held, count, dest) = (connections.clone(), accepted.clone(), upstream.clone());
    std::thread::spawn(move || {
        for incoming in proxy.incoming() {
            let Ok(mut client) = incoming else {
                break;
            };
            let Ok(mut server) = UnixStream::connect(&dest) else {
                break;
            };
            held.lock().unwrap().push(client.try_clone().unwrap());
            count.fetch_add(1, Ordering::Relaxed);
            let (mut client_copy, mut server_copy) =
                (client.try_clone().unwrap(), server.try_clone().unwrap());
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut client, &mut server);
                let _ = server.shutdown(Shutdown::Both);
            });
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut server_copy, &mut client_copy);
                let _ = client_copy.shutdown(Shutdown::Both);
            });
        }
    });
    let reader = TopicReader::start(socket);
    let mut bus = Client::connect(&upstream).unwrap();
    let receive = |expected: &[u8]| {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if reader.drain().iter().any(|e| e.payload == expected) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("topic was not delivered after connection change");
    };
    bus.topic_publish("events:faults", b"+\t42\tengine", 200)
        .unwrap();
    receive(b"+\t42\tengine");
    for connection in connections.lock().unwrap().drain(..) {
        connection.shutdown(Shutdown::Both).unwrap();
    }
    bus.topic_publish("ota:errors", b"after reconnect", 200)
        .unwrap();
    receive(b"after reconnect");
    assert!(accepted.load(Ordering::Relaxed) >= 2);
    drop(reader);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn missing_broker_is_retried_and_both_retained_streams_are_delivered() {
    let dir = std::env::temp_dir().join(format!(
        "uplink-topics-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let reader = TopicReader::start(socket.clone());
    std::thread::sleep(Duration::from_millis(120));
    let broker = Broker::new(Schema::load(), dir.join("settings.toml"));
    broker.seed_settings().unwrap();
    let listener = bind(&socket).unwrap();
    std::thread::spawn(move || {
        let _ = serve(Arc::new(broker), listener);
    });
    let mut bus = Client::connect(&socket).unwrap();
    bus.topic_publish("events:faults", b"+\t42\tengine", 200)
        .unwrap();
    bus.topic_publish(
        "ota:errors",
        b"{\"event\":\"error\",\"code\":\"download\"}",
        200,
    )
    .unwrap();
    let mut delivered = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while delivered.len() < 2 && Instant::now() < deadline {
        delivered.extend(reader.drain());
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(delivered.len(), 2);
    assert!(delivered.iter().any(|e| e.topic == "events:faults"));
    assert!(delivered.iter().any(|e| e.topic == "ota:errors"));
    assert_eq!(reader.take_dropped(), 0);
    drop(reader);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn idle_topic_reader_stops_immediately_without_waiting_for_poll_timeout() {
    let dir = std::env::temp_dir().join(format!(
        "uplink-topics-stop-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let broker = Broker::new(Schema::load(), dir.join("settings.toml"));
    broker.seed_settings().unwrap();
    let listener = bind(&socket).unwrap();
    std::thread::spawn(move || {
        let _ = serve(Arc::new(broker), listener);
    });

    let mut reader = TopicReader::start(socket.clone());
    // Confirm the subscription is active and settled in idle poll(2).
    let mut bus = Client::connect(&socket).unwrap();
    bus.topic_publish("events:faults", b"+\t1\tengine", 200)
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if !reader.drain().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    let started = Instant::now();
    reader.stop();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(200),
        "idle TopicReader::stop() took {elapsed:?} (expected immediate wake)"
    );
    let _ = std::fs::remove_dir_all(dir);
}
