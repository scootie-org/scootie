//! SIGTERM cleanup for the telemetry service: `Service::stop` closes the cloud link
//! (a connected session is dropped, not left half-open) and marks the
//! connection down. The offline buffer is in-memory by design, so there is no
//! durable file to persist — the test pins that the stop path touches only the
//! link.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use scootie_bus::broker::{bind, serve, Broker};
use scootie_bus::settings::Schema;
use scootie_telemetry::device::{CloudLink, Frame, LinkError};
use scootie_telemetry::{Service, ServiceConfig};

fn frame_text(frame: Frame) -> String {
    match frame {
        Frame::Text(text) => text,
        Frame::Binary(bytes) => format!("<binary:{}>", bytes.len()),
    }
}

#[derive(Default)]
struct FakeLink {
    frames: Vec<String>,
    closes: usize,
    /// Frames the server "sent", popped by recv.
    inbound: Vec<String>,
}

impl CloudLink for FakeLink {
    fn connect(&mut self, _server_url: &str) -> Result<(), LinkError> {
        Ok(())
    }
    fn send(&mut self, frame: Frame) -> Result<(), LinkError> {
        self.frames.push(frame_text(frame));
        Ok(())
    }
    fn recv(&mut self) -> Result<Option<Frame>, LinkError> {
        Ok(if self.inbound.is_empty() {
            None
        } else {
            Some(Frame::Text(self.inbound.remove(0)))
        })
    }
    fn close(&mut self) {
        self.closes += 1;
    }
}

struct Rig {
    dir: std::path::PathBuf,
    bus: scootie_bus::client::Client,
    svc: Service,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Rig {
    fn new() -> Rig {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "scootie-telemetry-stop-{}-{nanos}",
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
        let mut bus = scootie_bus::client::Client::connect(&socket).expect("connect broker");
        let cfg = ServiceConfig {
            server_url: "ws://127.0.0.1:1".to_string(),
            identifier: "V1".to_string(),
            token: "t".to_string(),
            ..ServiceConfig::default()
        };
        let mut svc = Service::new(cfg);
        svc.start(&mut bus).expect("service start");
        Rig { dir, bus, svc }
    }
}

#[test]
fn stop_closes_a_connected_link() {
    let mut rig = Rig::new();
    let mut link = FakeLink::default();
    // The first advance dials; the auth frame goes out.
    rig.svc.advance_to(0, &mut rig.bus, &mut link);
    // The server's acknowledgement completes the handshake.
    link.inbound
        .push("{\"type\":\"auth_response\",\"status\":\"success\"}".to_string());
    rig.svc.pump(&mut rig.bus, &mut link);
    assert!(rig.svc.connected(), "precondition: the link is up");
    let frames_before = link.frames.len();

    rig.svc.stop(&mut link);

    assert_eq!(link.closes, 1, "a stop must close the cloud link");
    assert!(!rig.svc.connected(), "the service must report disconnected");
    assert_eq!(
        link.frames.len(),
        frames_before,
        "a stop must not start a new flush over the dying link"
    );
}

/// A stop before any connection still closes (the transport's close is
/// idempotent) and is safe to repeat.
#[test]
fn stop_before_connect_is_idempotent() {
    let mut rig = Rig::new();
    let mut link = FakeLink::default();
    rig.svc.stop(&mut link);
    rig.svc.stop(&mut link);
    assert_eq!(link.closes, 2);
    assert!(!rig.svc.connected());
}

#[test]
fn remote_config_requires_authentication_and_is_explicitly_rejected() {
    let mut rig = Rig::new();
    let mut link = FakeLink::default();
    rig.svc.advance_to(0, &mut rig.bus, &mut link);
    let update = r#"{"type":"config_update","deltas":{"environment":"development","scooter.token":"secret"},"restart":true}"#;
    link.inbound.push(update.to_string());
    rig.svc.pump(&mut rig.bus, &mut link);
    assert!(!link.frames.iter().any(|f| f.contains("config_update")));
    link.inbound
        .push(r#"{"type":"auth_response","status":"success"}"#.to_string());
    rig.svc.pump(&mut rig.bus, &mut link);
    link.inbound.push(update.to_string());
    rig.svc.pump(&mut rig.bus, &mut link);
    assert!(link
        .frames
        .iter()
        .any(|f| f.contains("remote configuration is unsupported")
            && f.contains("\"status\":\"error\"")));
    assert!(rig.svc.connected(), "restart was not accepted");
    assert!(!link.frames.iter().any(|line| line.contains("secret")));
}

#[test]
fn broker_fault_and_ota_topics_reach_cloud_with_existing_event_names() {
    let mut rig = Rig::new();
    let mut link = FakeLink::default();
    // Queue while offline, then deliver after authentication.
    rig.svc.topic_event("events:faults", b"+\t42\tengine");
    rig.svc.topic_event(
        "ota:errors",
        br#"{"event":"error","component":"mdb","code":"download","message":"offline"}"#,
    );
    rig.svc.advance_to(0, &mut rig.bus, &mut link);
    link.inbound
        .push(r#"{"type":"auth_response","status":"success"}"#.to_string());
    rig.svc.pump(&mut rig.bus, &mut link);
    assert!(link
        .frames
        .iter()
        .any(|f| f.contains("\"event\":\"fault\"") && f.contains("\"code\":42")));
    assert!(link
        .frames
        .iter()
        .any(|f| f.contains("\"event\":\"ota_error\"") && f.contains("download")));
    let count = rig.svc.stats().events_sent;
    rig.svc.topic_event("events:faults", b"malformed");
    rig.svc.topic_event("ota:errors", br#"{"event":"reset"}"#);
    rig.svc.pump(&mut rig.bus, &mut link);
    assert_eq!(rig.svc.stats().events_sent, count);
}

#[test]
fn rejected_authentication_closes_then_retries_and_can_recover() {
    let mut rig = Rig::new();
    let mut link = FakeLink::default();
    rig.svc.advance_to(0, &mut rig.bus, &mut link);
    link.inbound
        .push(r#"{"type":"auth_response","status":"error","error":"invalid credentials"}"#.into());
    rig.svc.pump(&mut rig.bus, &mut link);
    assert!(!rig.svc.connected());
    assert_eq!(link.closes, 1);
    let frames = link.frames.len();
    rig.svc.advance_to(700, &mut rig.bus, &mut link);
    assert_eq!(link.frames.len(), frames);
    rig.svc.advance_to(2_000, &mut rig.bus, &mut link);
    assert_eq!(link.frames.len(), frames + 1);
    link.inbound
        .push(r#"{"type":"auth_response","status":"success"}"#.into());
    rig.svc.pump(&mut rig.bus, &mut link);
    assert!(rig.svc.connected());
}

#[test]
fn silent_authentication_has_a_deadline_and_late_replies_do_not_authenticate() {
    let mut rig = Rig::new();
    let mut link = FakeLink::default();
    rig.svc.advance_to(0, &mut rig.bus, &mut link);
    rig.svc.advance_to(9999, &mut rig.bus, &mut link);
    assert_eq!(link.closes, 0);
    rig.svc.advance_to(10_000, &mut rig.bus, &mut link);
    assert_eq!(link.closes, 1);
    link.inbound
        .push(r#"{"type":"auth_response","status":"success"}"#.into());
    rig.svc.pump(&mut rig.bus, &mut link);
    assert!(!rig.svc.connected());
    let frames = link.frames.len();
    rig.svc.advance_to(10_700, &mut rig.bus, &mut link);
    assert_eq!(link.frames.len(), frames);
    rig.svc.advance_to(12_500, &mut rig.bus, &mut link);
    assert_eq!(link.frames.len(), frames + 1);
    link.inbound
        .push(r#"{"type":"auth_response","status":"success"}"#.into());
    rig.svc.pump(&mut rig.bus, &mut link);
    assert!(rig.svc.connected());
    // The old deadline must not terminate the newly authenticated session.
    rig.svc.advance_to(21_000, &mut rig.bus, &mut link);
    assert!(rig.svc.connected());
}
