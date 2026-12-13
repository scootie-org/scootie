use super::*;
use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

const TPV: &str = r#"{"class":"TPV","device":"/dev/ttyUSB1","mode":3,"time":"2026-04-10T12:00:00.000Z","lat":52.5,"lon":13.4,"alt":34.5,"track":182.25,"speed":3.0,"eph":4.2,"eps":0.3,"ept":0.005}"#;
const SKY: &str = r#"{"class":"SKY","hdop":0.9,"vdop":1.4,"pdop":1.7,"satellites":[{"PRN":1,"used":true,"ss":30.0},{"PRN":2,"used":false,"ss":41.5},{"PRN":3,"used":false,"ss":0}]}"#;

#[test]
fn tpv_is_parsed_with_every_field() {
    let Some(Report::Tpv(tpv)) = parse_line(TPV) else {
        panic!("expected TPV");
    };
    assert_eq!(
        tpv,
        Tpv {
            mode: 3,
            time: Some("2026-04-10T12:00:00.000Z".into()),
            lat: 52.5,
            lon: 13.4,
            alt: 34.5,
            track: 182.25,
            speed: 3.0,
            eph: 4.2,
            eps: 0.3,
            ept: 0.005,
        }
    );
    assert_eq!(tpv.time_ms(), parse_rfc3339("2026-04-10T12:00:00.000Z"));
}

#[test]
fn partial_tpv_defaults_missing_fields() {
    let Some(Report::Tpv(tpv)) = parse_line(r#"{"class":"TPV","mode":0}"#) else {
        panic!("expected TPV");
    };
    assert_eq!(tpv.mode, 0);
    assert_eq!(tpv.time, None);
    assert_eq!(tpv.time_ms(), None);
    assert_eq!(tpv.lat, 0.0);
    assert_eq!(tpv.ept, 0.0);
}

#[test]
fn sky_is_parsed_with_satellites_and_dops() {
    let Some(Report::Sky(sky)) = parse_line(SKY) else {
        panic!("expected SKY");
    };
    assert_eq!(sky.hdop, 0.9);
    assert_eq!(sky.vdop, 1.4);
    assert_eq!(sky.pdop, 1.7);
    assert_eq!(
        sky.satellites,
        vec![
            Satellite {
                used: true,
                ss: 30.0
            },
            Satellite {
                used: false,
                ss: 41.5
            },
            Satellite {
                used: false,
                ss: 0.0
            },
        ]
    );
}

#[test]
fn sky_without_satellites_is_empty() {
    let Some(Report::Sky(sky)) = parse_line(r#"{"class":"SKY","hdop":1}"#) else {
        panic!("expected SKY");
    };
    assert!(sky.satellites.is_empty());
    assert_eq!(sky.pdop, 0.0);
}

#[test]
fn malformed_and_other_classes_are_ignored() {
    for line in [
        "",
        "  ",
        "not json",
        "[]",
        r#"{"class":"GST","rms":1.2}"#,
        r#"{"no":"class"}"#,
        r#"{"class":42}"#,
    ] {
        assert_eq!(parse_line(line), None, "{line:?}");
    }
}

#[test]
fn tcp_session_roundtrips_reports_and_ignores_noise() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut buf = [0u8; 256];
        let n = socket.read(&mut buf).unwrap();
        let watch = String::from_utf8_lossy(&buf[..n]).to_string();
        assert!(watch.contains("?WATCH="), "watch command: {watch:?}");
        socket.write_all(SKY.as_bytes()).unwrap();
        socket.write_all(b"\nnoise\n").unwrap();
        socket.write_all(TPV.as_bytes()).unwrap();
        socket.write_all(b"\n").unwrap();
        // Hold the connection open until the client closes it.
        let _ = socket.read(&mut buf);
    });

    let mut session = TcpSession::new(&addr);
    session.connect().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut reports = Vec::new();
    while reports.len() < 2 && Instant::now() < deadline {
        reports.extend(session.poll().unwrap());
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(reports.len(), 2, "{reports:?}");
    assert!(matches!(reports[0], Report::Sky(_)));
    assert!(matches!(reports[1], Report::Tpv(_)));
    session.close();
    // A closed session drains nothing.
    assert!(session.poll().unwrap().is_empty());
    drop(session);
    server.join().unwrap();
}

#[test]
fn closed_socket_is_an_error_not_a_silent_stall() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        drop(socket);
    });
    let mut session = TcpSession::new(&addr);
    session.connect().unwrap();
    server.join().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut result = Ok(Vec::new());
    while Instant::now() < deadline {
        result = session.poll();
        if result.is_err() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    // EOF and RST are both disconnects; either must surface as an error
    // rather than an endless empty poll.
    let err = result.expect_err("closed socket must be reported");
    let err = err.to_string();
    assert!(err.contains("closed") || err.contains("reset"), "{err}");
}

#[test]
fn a_silent_socket_is_an_empty_poll_not_a_disconnect() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        thread::sleep(Duration::from_millis(300));
        drop(socket);
    });
    let mut session = TcpSession::new(&addr);
    session.connect().unwrap();
    for _ in 0..5 {
        assert_eq!(session.poll().unwrap(), Vec::new());
    }
    drop(session);
    server.join().unwrap();
}

#[test]
fn an_overlong_buffered_line_is_a_failure() {
    let mut session = TcpSession::new("127.0.0.1:1");
    session.pending = vec![b'a'; MAX_LINE + 1];
    assert!(session.poll().unwrap_err().to_string().contains("too long"));
}

#[test]
fn connect_to_a_dead_port_fails() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    drop(listener);
    let mut session = TcpSession::new(addr);
    assert!(session.connect().is_err());
    assert!(session.poll().unwrap().is_empty());
}
