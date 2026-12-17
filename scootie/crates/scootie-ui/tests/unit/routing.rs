use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;

#[test]
fn routing_tiles_present_requires_manifest_and_pack() {
    let dir = std::env::temp_dir().join(format!(
        "scootie-routing-tiles-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let manifest = dir.join("manifest.json");
    let pack = dir.join("base.pack");

    assert!(!routing_tiles_present_at(&manifest, &pack));
    std::fs::write(&manifest, b"{}").unwrap();
    assert!(!routing_tiles_present_at(&manifest, &pack));
    std::fs::write(&pack, b"pack").unwrap();
    assert!(routing_tiles_present_at(&manifest, &pack));
    std::fs::write(&manifest, b"").unwrap();
    assert!(!routing_tiles_present_at(&manifest, &pack));
    std::fs::write(&manifest, b"{}").unwrap();
    std::fs::write(&pack, b"").unwrap();
    assert!(!routing_tiles_present_at(&manifest, &pack));

    std::fs::remove_dir_all(&dir).unwrap();
}

/// Read one complete HTTP/1.1 request (headers + `Content-Length` body) from a mock server socket.
fn read_http_request(stream: &mut TcpStream) -> String {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut head = String::new();
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        if n == 0 {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            }
        }
        head.push_str(&line);
        if line == "\r\n" || line == "\n" {
            break;
        }
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body).unwrap();
    }
    head.push_str(&String::from_utf8_lossy(&body));
    head
}

/// Encode a sequence of LatLng points with Google Polyline6 for round-trip tests.
fn encode_polyline6(points: &[LatLng]) -> String {
    fn encode_signed(v: i64, out: &mut String) {
        let mut x = if v < 0 { !(v << 1) } else { v << 1 } as u64;
        loop {
            let mut chunk = (x & 0x1F) as u8;
            x >>= 5;
            if x != 0 {
                chunk |= 0x20;
            }
            out.push((chunk + 63) as char);
            if x == 0 {
                break;
            }
        }
    }
    let mut out = String::new();
    let mut prev_lat = 0i64;
    let mut prev_lon = 0i64;
    for p in points {
        let lat = (p.lat * 1e6).round() as i64;
        let lon = (p.lon * 1e6).round() as i64;
        encode_signed(lat - prev_lat, &mut out);
        encode_signed(lon - prev_lon, &mut out);
        prev_lat = lat;
        prev_lon = lon;
    }
    out
}

#[test]
fn polyline6_round_trips_berlin_coordinates_and_handles_truncation() {
    let pts = vec![
        LatLng::new(52.520008, 13.404954),
        LatLng::new(52.521500, 13.407100),
        LatLng::new(52.523012, 13.410555),
    ];
    let encoded = encode_polyline6(&pts);
    let decoded = decode_polyline6(&encoded);
    assert_eq!(decoded.len(), pts.len());
    for (a, b) in pts.iter().zip(decoded.iter()) {
        assert!((a.lat - b.lat).abs() < 1e-6);
        assert!((a.lon - b.lon).abs() < 1e-6);
    }
    assert!(decode_polyline6("").is_empty());
    // Truncated string returns whatever complete pairs were decoded without panicking.
    let truncated = &encoded[..encoded.len() - 1];
    assert!(decode_polyline6(truncated).len() < pts.len());
}

#[test]
fn router_request_matches_motor_scooter_polyline6_contract() {
    let from = LatLng::new(52.52, 13.405);
    let to = LatLng::new(52.53, 13.42);
    let req = build_route_request(from, to, Some(90.0));
    assert_eq!(req["costing"], "motor_scooter");
    assert_eq!(req["shape_format"], "polyline6");
    assert_eq!(req["units"], "kilometers");
    assert_eq!(req["directions_options"]["units"], "kilometers");
    assert_eq!(req["locations"][0]["heading"], 90.0);
    assert_eq!(req["locations"][0]["heading_tolerance"], 45);
    assert_eq!(req["locations"][1]["type"], "break");
}

#[test]
fn router_maneuver_mapping_covers_turns_roundabouts_and_arrival() {
    assert_eq!(map_maneuver_code(1), "straight");
    assert_eq!(map_maneuver_code(4), "arrive");
    assert_eq!(map_maneuver_code(10), "turn-right");
    assert_eq!(map_maneuver_code(15), "turn-left");
    assert_eq!(map_maneuver_code(11), "turn-sharp-right");
    assert_eq!(map_maneuver_code(14), "turn-sharp-left");
    assert_eq!(map_maneuver_code(13), "u-turn-left");
    assert_eq!(map_maneuver_code(26), "roundabout");
    assert_eq!(map_maneuver_code(27), "roundabout-exit");
}

#[test]
fn parse_and_track_router_route_progress_and_off_route_detection() {
    let pts = vec![
        LatLng::new(52.520000, 13.400000),
        LatLng::new(52.520000, 13.405000), // ~339 m east
        LatLng::new(52.523000, 13.405000), // ~334 m north
    ];
    let shape = encode_polyline6(&pts);
    let body = serde_json::json!({
        "trip": {
            "legs": [{
                "shape": shape,
                "summary": { "length": 0.673, "time": 120.0 },
                "maneuvers": [
                    {
                        "type": 1,
                        "length": 0.339,
                        "time": 60.0,
                        "begin_shape_index": 0,
                        "instruction": "Head east on Karl-Liebknecht-Straße.",
                        "street_names": ["Karl-Liebknecht-Straße"]
                    },
                    {
                        "type": 15,
                        "length": 0.334,
                        "time": 60.0,
                        "begin_shape_index": 1,
                        "instruction": "Turn left onto Torstraße.",
                        "street_names": ["Torstraße"]
                    },
                    {
                        "type": 4,
                        "length": 0.0,
                        "time": 0.0,
                        "begin_shape_index": 2,
                        "instruction": "You have arrived at your destination."
                    }
                ]
            }]
        }
    })
    .to_string();

    let route = parse_route_response(body.as_bytes()).expect("valid route");
    assert_eq!(route.waypoints.len(), 3);
    assert_eq!(route.maneuvers.len(), 3);
    assert!(route.geojson.contains("\"LineString\""));

    // Midway along segment 0: on-route, next upcoming maneuver after start is Turn Left (~170 m).
    let mid_seg0 = LatLng::new(52.520000, 13.402500);
    let p0 = evaluate_progress(&route, mid_seg0);
    assert!(!p0.off_route);
    assert!(!p0.arrived);
    assert!(p0.remaining_m > 450.0 && p0.remaining_m < 560.0);

    // On segment 1 (past start maneuver): start is hidden, heading to destination.
    let mid_seg1 = LatLng::new(52.521500, 13.405000);
    let p1 = evaluate_progress(&route, mid_seg1);
    assert_eq!(p1.segment_idx, 1);
    assert!(!p1.off_route);
    assert_eq!(p1.maneuver, "turn-left");

    // 200 m north of segment 0: off-route triggers reroute.
    let off = LatLng::new(52.522000, 13.402500);
    let p_off = evaluate_progress(&route, off);
    assert!(p_off.off_route);
    assert!(p_off.off_route_m > OFF_ROUTE_THRESHOLD_M);

    // At destination: arrived.
    let p_arr = evaluate_progress(&route, pts[2]);
    assert!(p_arr.arrived);
    assert_eq!(p_arr.maneuver, "arrive");
}

#[test]
fn query_router_talks_http_to_local_mock_server_and_handles_unavailable() {
    let pts = vec![
        LatLng::new(52.520000, 13.400000),
        LatLng::new(52.521000, 13.402000),
    ];
    let response_json = serde_json::json!({
        "trip": {
            "legs": [{
                "shape": encode_polyline6(&pts),
                "summary": { "length": 0.175, "time": 35.0 },
                "maneuvers": [
                    {
                        "type": 10,
                        "length": 0.175,
                        "time": 35.0,
                        "begin_shape_index": 0,
                        "instruction": "Turn right onto Alexanderstraße.",
                        "street_names": ["Alexanderstraße"]
                    },
                    {
                        "type": 4,
                        "length": 0.0,
                        "time": 0.0,
                        "begin_shape_index": 1,
                        "instruction": "Arrive."
                    }
                ]
            }]
        }
    })
    .to_string();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let req = read_http_request(&mut stream);
        assert!(req.starts_with("POST /route HTTP/1.1"));
        assert!(req.contains("\"motor_scooter\""));
        let http = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            response_json.len(),
            response_json
        );
        stream.write_all(http.as_bytes()).unwrap();
    });

    let url = format!("http://{addr}/route");
    let route = query_router(
        &url,
        pts[0],
        pts[1],
        Some(45.0),
        Duration::from_secs(1),
        Duration::from_secs(1),
    )
    .expect("mock router route succeeds");
    server.join().unwrap();
    assert_eq!(route.waypoints.len(), 2);
    assert_eq!(route.maneuvers[0].street_name, "Alexanderstraße");

    // Closed port degrades cleanly with an error instead of hanging or panicking.
    let err = query_router(
        &url,
        pts[0],
        pts[1],
        None,
        Duration::from_millis(200),
        Duration::from_millis(200),
    );
    assert!(err.is_err());
}

#[test]
fn formatting_helpers_match_compact_hud() {
    assert_eq!(format_distance_m(85), "85 m");
    assert_eq!(format_distance_m(1450), "1.4 km");
    assert_eq!(format_duration_s(0), "");
    assert_eq!(format_duration_s(45), "1 min");
    assert_eq!(format_duration_s(840), "14 min");
    assert_eq!(format_duration_s(4320), "1 h 12 m");
}

#[test]
fn locate_url_and_response_parse_road_name_and_speed_limit() {
    assert_eq!(
        locate_url_from_route_url("http://127.0.0.1:8002/route"),
        "http://127.0.0.1:8002/locate"
    );

    let body = serde_json::json!([{
        "edges": [{
            "edge_info": { "names": ["Schillerstraße", "B 2"] },
            "edge": { "speed_limit": 30, "speed": 30 }
        }]
    }])
    .to_string();
    let ctx = parse_locate_response(body.as_bytes()).expect("valid locate response");
    assert_eq!(ctx.road_name.as_deref(), Some("Schillerstraße"));
    assert_eq!(ctx.speed_limit.as_deref(), Some("30"));

    // Unlimited (255) maps to "none", 0 (untagged) maps to None.
    let unlim = serde_json::json!([{ "edges": [{ "edge_info": { "names": [] }, "edge": { "speed_limit": 255 } }] }]).to_string();
    let ctx_u = parse_locate_response(unlim.as_bytes()).unwrap();
    assert_eq!(ctx_u.road_name, None);
    assert_eq!(ctx_u.speed_limit.as_deref(), Some("none"));

    let untagged = serde_json::json!([{ "edges": [{ "edge_info": { "names": ["Torstraße"] }, "edge": { "speed_limit": 0 } }] }]).to_string();
    let ctx_0 = parse_locate_response(untagged.as_bytes()).unwrap();
    assert_eq!(ctx_0.road_name.as_deref(), Some("Torstraße"));
    assert_eq!(ctx_0.speed_limit, None);
}

#[test]
fn query_router_locate_talks_to_local_mock_server() {
    let response_json = serde_json::json!([{
        "edges": [{
            "edge_info": { "names": ["Unter den Linden"] },
            "edge": { "speed_limit": 50 }
        }]
    }])
    .to_string();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let req = read_http_request(&mut stream);
        assert!(req.starts_with("POST /locate HTTP/1.1"));
        assert!(req.contains("\"verbose\":true"));
        let http = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            response_json.len(),
            response_json
        );
        stream.write_all(http.as_bytes()).unwrap();
    });

    let ctx = query_router_locate(
        &format!("http://{addr}/locate"),
        LatLng::new(52.5170, 13.3888),
        Some(90.0),
        Duration::from_secs(1),
        Duration::from_secs(1),
    )
    .expect("mock locate succeeds");
    server.join().unwrap();
    assert_eq!(ctx.road_name.as_deref(), Some("Unter den Linden"));
    assert_eq!(ctx.speed_limit.as_deref(), Some("50"));
}

#[test]
fn query_router_succeeds_against_keep_alive_server_without_eof() {
    // Regression test for keep-alive HTTP daemons that reply with Content-Length
    // + Connection: Keep-Alive and keep the TCP socket open even when the client
    // sends Connection: close.
    let pts = vec![
        LatLng::new(52.520000, 13.400000),
        LatLng::new(52.521000, 13.402000),
    ];
    let response_json = serde_json::json!({
        "trip": {
            "legs": [{
                "shape": encode_polyline6(&pts),
                "summary": { "length": 0.2, "time": 25.0 },
                "maneuvers": [
                    {
                        "type": 1,
                        "length": 0.2,
                        "time": 25.0,
                        "begin_shape_index": 0,
                        "instruction": "Head northeast on Alexanderstraße.",
                        "street_names": ["Alexanderstraße"]
                    },
                    {
                        "type": 4,
                        "length": 0.0,
                        "time": 0.0,
                        "begin_shape_index": 1,
                        "instruction": "You have arrived."
                    }
                ]
            }]
        }
    })
    .to_string();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 2048];
        let _ = stream.read(&mut buf).unwrap();
        let http = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json;charset=utf-8\r\nContent-Length: {}\r\nConnection: Keep-Alive\r\n\r\n{}",
            response_json.len(),
            response_json
        );
        stream.write_all(http.as_bytes()).unwrap();
        stream.flush().unwrap();
        // Hold the connection open until the client has returned to prove we
        // do not wait for EOF.
        let _ = done_rx.recv_timeout(Duration::from_secs(5));
    });

    let route = query_router(
        &format!("http://{addr}/route"),
        pts[0],
        pts[1],
        Some(45.0),
        Duration::from_millis(500),
        Duration::from_millis(500),
    )
    .expect("keep-alive Content-Length response must not time out waiting for EOF");
    let _ = done_tx.send(());
    server.join().unwrap();
    assert_eq!(route.waypoints.len(), 2);
    assert_eq!(route.maneuvers[0].street_name, "Alexanderstraße");
}

#[test]
fn query_router_locate_handles_keep_alive_chunked_response() {
    let part1 = r#"[{"edges":[{"edge_info":{"names":["Friedrichstraße"]},"#;
    let part2 = r#""edge":{"speed_limit":30}}]}]"#;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 2048];
        let _ = stream.read(&mut buf).unwrap();
        let http = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: Keep-Alive\r\n\r\n{:x}\r\n{}\r\n{:x}\r\n{}\r\n0\r\n\r\n",
            part1.len(),
            part1,
            part2.len(),
            part2
        );
        stream.write_all(http.as_bytes()).unwrap();
        stream.flush().unwrap();
        let _ = done_rx.recv_timeout(Duration::from_secs(5));
    });

    let ctx = query_router_locate(
        &format!("http://{addr}/locate"),
        LatLng::new(52.5170, 13.3888),
        None,
        Duration::from_millis(500),
        Duration::from_millis(500),
    )
    .expect("keep-alive chunked response succeeds without EOF");
    let _ = done_tx.send(());
    server.join().unwrap();
    assert_eq!(ctx.road_name.as_deref(), Some("Friedrichstraße"));
    assert_eq!(ctx.speed_limit.as_deref(), Some("30"));
}

#[test]
fn query_router_non_200_keep_alive_returns_status_immediately() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 2048];
        let _ = stream.read(&mut buf).unwrap();
        let body = r#"{"error_code":171,"error":"No suitable edges near location"}"#;
        let http = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: Keep-Alive\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(http.as_bytes()).unwrap();
        stream.flush().unwrap();
        let _ = done_rx.recv_timeout(Duration::from_secs(5));
    });

    let err = query_router(
        &format!("http://{addr}/route"),
        LatLng::new(52.52, 13.40),
        LatLng::new(52.53, 13.41),
        None,
        Duration::from_millis(500),
        Duration::from_millis(500),
    )
    .expect_err("HTTP 400 must fail");
    let _ = done_tx.send(());
    server.join().unwrap();
    assert_eq!(err, "router HTTP 400");
}

#[test]
fn query_router_rejects_oversized_response_body() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = read_http_request(&mut stream);
        let huge_len = MAX_RESPONSE_BODY_BYTES + 1;
        let http = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {huge_len}\r\nConnection: close\r\n\r\n"
        );
        let _ = stream.write_all(http.as_bytes());
        let _ = stream.flush();
    });

    let err = query_router_locate(
        &format!("http://{addr}/locate"),
        LatLng::new(52.5170, 13.3888),
        None,
        Duration::from_millis(500),
        Duration::from_millis(500),
    )
    .expect_err("oversized Content-Length must be rejected");
    server.join().unwrap();
    assert_eq!(err, "router response too large");
}

#[test]
fn persistent_agent_reuses_keep_alive_connection() {
    let resp1 = r#"[{"edges":[{"edge_info":{"names":["Torstraße"]},"edge":{"speed_limit":50}}]}]"#;
    let resp2 =
        r#"[{"edges":[{"edge_info":{"names":["Rosenthaler Straße"]},"edge":{"speed_limit":30}}]}]"#;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        // Accept ONLY ONE TCP connection and serve both requests on it.
        let (mut stream, _) = listener.accept().unwrap();
        for body in [resp1, resp2] {
            let req = read_http_request(&mut stream);
            assert!(req.starts_with("POST /locate HTTP/1.1"));
            let http = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(http.as_bytes()).unwrap();
            stream.flush().unwrap();
        }
    });

    let agent = build_agent(Duration::from_millis(500), Duration::from_millis(500));
    let url = format!("http://{addr}/locate");
    let ctx1 = query_router_locate_with(&agent, &url, LatLng::new(52.52, 13.40), None)
        .expect("first keep-alive request");
    let ctx2 = query_router_locate_with(&agent, &url, LatLng::new(52.53, 13.41), None)
        .expect("second keep-alive request on same socket");
    server.join().unwrap();
    assert_eq!(ctx1.road_name.as_deref(), Some("Torstraße"));
    assert_eq!(ctx2.road_name.as_deref(), Some("Rosenthaler Straße"));
}
