//! Loopback proof for the real cloud transport: a tiny `tungstenite` server
//! accepts the upgrade, checks the one outbound text frame and sends one
//! inbound command. The client's `recv` must report "no frame" while the
//! server is silent, never block the service pump.

use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

use scootie_telemetry::device::{CloudLink, Frame};
use scootie_telemetry::ws::WsCloud;
use tungstenite::Message;

#[test]
fn delayed_handshake_uses_connect_budget_then_switches_to_short_poll_budget() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        // Simulate cellular round-trip latency, longer than the 20 ms poll
        // timeout but comfortably within the connection setup budget.
        thread::sleep(Duration::from_millis(150));
        let mut ws = tungstenite::accept(stream).expect("server handshake");
        let auth = ws.read().expect("client frame");
        assert_eq!(
            auth,
            Message::Text("{\"type\":\"auth\",\"identifier\":\"V1\"}".into())
        );
        // Stay silent long enough for the client's first poll to time out.
        thread::sleep(Duration::from_millis(120));
        ws.send(Message::Binary(vec![1, 2, 3].into()))
            .expect("server binary frame");
        ws.send(Message::Text(
            "{\"type\":\"command\",\"request_id\":\"r1\",\"command\":\"ping\"}".into(),
        ))
        .expect("server command");
        let _ = ws.read();
    });

    let mut cloud = WsCloud::with_timeouts(Duration::from_secs(2), Duration::from_millis(20));
    cloud
        .connect(&format!("ws://{addr}"))
        .expect("client handshake");
    cloud
        .send(Frame::Text(
            "{\"type\":\"auth\",\"identifier\":\"V1\"}".into(),
        ))
        .expect("send auth");

    // The server is sleeping: a blocking read would hang here forever.
    let started = Instant::now();
    assert_eq!(cloud.recv().expect("silent poll"), None);
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "recv blocked instead of polling: {:?}",
        started.elapsed()
    );

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut frames = Vec::new();
    while frames.len() < 2 {
        if let Some(frame) = cloud.recv().expect("receive frame") {
            frames.push(frame);
        } else {
            assert!(
                Instant::now() < deadline,
                "missing inbound frames: {frames:?}"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
    assert_eq!(frames[0], Frame::Binary(vec![1, 2, 3]));
    assert_eq!(
        frames[1],
        Frame::Text("{\"type\":\"command\",\"request_id\":\"r1\",\"command\":\"ping\"}".into())
    );

    cloud.close();
    server.join().expect("server thread");
}

#[test]
fn connect_rejects_an_unsupported_scheme_without_dialing() {
    let mut cloud = WsCloud::new();
    let err = cloud.connect("https://example.invalid").unwrap_err();
    assert!(format!("{err}").contains("scheme"), "{err}");
}

#[test]
fn send_without_a_connection_is_offline() {
    let mut cloud = WsCloud::new();
    let err = cloud.send(Frame::Text("{}".into())).unwrap_err();
    assert!(format!("{err}").contains("no cloud connection"), "{err}");
}

#[test]
fn binary_frames_round_trip_and_pings_refresh_liveness() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        let mut ws = tungstenite::accept(stream).expect("server handshake");
        let frame = ws.read().expect("client frame");
        assert_eq!(frame, Message::Binary(vec![9, 8, 7].into()));
        ws.send(Message::Ping(vec![0x42].into())).expect("ping");
        ws.send(Message::Binary(vec![1, 3, 5].into()))
            .expect("binary");
        let _ = ws.read();
    });

    let mut cloud = WsCloud::new();
    cloud
        .connect(&format!("ws://{addr}"))
        .expect("client connect");
    assert!(!cloud.take_inbound_activity());
    cloud
        .send(Frame::Binary(vec![9, 8, 7]))
        .expect("send binary");
    assert!(!cloud.stale(Duration::from_secs(30)));

    let deadline = Instant::now() + Duration::from_secs(2);
    let frame = loop {
        if let Some(frame) = cloud.recv().expect("recv") {
            break frame;
        }
        assert!(Instant::now() < deadline, "no binary frame");
        thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(frame, Frame::Binary(vec![1, 3, 5]));
    assert!(
        cloud.take_inbound_activity(),
        "ping and binary read must mark inbound activity"
    );
    cloud.close();
    server.join().expect("server thread");
}
