//! Modem fault set (`internet` codes 1/2/3) raised on the bus.
//!
//! These tests run against the **real `scootie-broker` process** (the same
//! pattern as `crates/scootie-bus/tests/bus_integration.rs`): a private socket,
//! a private settings file, and only the shipped `scootie_bus::client::Client`.
//! The broker owns change detection, so the assertions are about what a real
//! consumer of `internet:fault` and `events:faults` can observe.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use scootie_bus::client::{Client, Notification};
use scootie_modem::bus::faults;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

/// Locate the `scootie-broker` binary the workspace built. A missing binary is a
/// hard failure with the repro, never an in-process fallback.
fn broker_binary() -> PathBuf {
    if let Some(p) = std::env::var_os("SCOOTIE_BROKER_BIN") {
        return PathBuf::from(p);
    }
    let ws = workspace_root();
    let mut looked = Vec::new();
    for prof in ["debug", "release"] {
        let p = ws.join("target").join(prof).join("scootie-broker");
        looked.push(p.clone());
        if p.is_file() {
            return p;
        }
    }
    panic!(
        "scootie-broker binary not found (looked in: {}).\n{}",
        looked
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", "),
        "repro: cargo build -p scootie-bus --bin scootie-broker"
    );
}

struct BrokerProc {
    child: Child,
    socket: PathBuf,
}

impl Drop for BrokerProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_broker(tag: &str) -> BrokerProc {
    let dir =
        std::env::temp_dir().join(format!("scootie-modem-faults-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let settings = dir.join("settings.toml");
    std::fs::write(&settings, "[scooter]\n").unwrap();
    let child = Command::new(broker_binary())
        .arg("--socket")
        .arg(&socket)
        .arg("--settings-file")
        .arg(&settings)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawning scootie-broker");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        assert!(
            Instant::now() < deadline,
            "broker never bound {}",
            socket.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    BrokerProc { child, socket }
}

fn connect(socket: &Path) -> Client {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match Client::connect(socket) {
            Ok(c) => return c,
            Err(e) => {
                assert!(
                    Instant::now() < deadline,
                    "connect {}: {e}",
                    socket.display()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

const WAIT: Duration = Duration::from_secs(2);

/// Fault codes 1/2/3 in fault group `internet`, exposing the `internet:fault`
/// set.
#[test]
fn faults_code_strings_and_descriptions_match_expected() {
    assert_eq!(faults::GROUP, "internet");
    assert_eq!(faults::CODE_RECOVERY_FAILED, "1");
    assert_eq!(faults::CODE_MODEM_UNAVAILABLE, "2");
    assert_eq!(faults::CODE_GPS_UNAVAILABLE, "3");
    assert_eq!(faults::DESC_RECOVERY_FAILED, "Modem recovery failed");
    assert_eq!(
        faults::modem_unavailable("no response to DMS"),
        "Modem unavailable: no response to DMS"
    );
    assert_eq!(
        faults::gps_unavailable("no fix in 10m"),
        "GPS unavailable: no fix in 10m"
    );
}

/// First raise adds the `internet:fault` member and one `events:faults` entry;
/// the second raise adds nothing; clear removes and appends; clearing an absent
/// fault is a no-op. Trigger text travels in the raise request (the broker's
/// stream keeps its own `+/- code group` payload).
#[test]
fn faults_raise_and_clear_are_change_only_on_the_real_broker() {
    let broker = start_broker("raise-clear");
    let mut bus = connect(&broker.socket);

    // Subscribe before any mutation; the broker emits set changes and topic
    // entries synchronously, so everything below is already queued when the
    // mutating call returns.
    let mut sub = connect(&broker.socket);
    sub.set_subscribe("internet:fault").unwrap();
    sub.topic_subscribe("events:faults", 0).unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || loop {
        match sub.next_notification() {
            Ok(n) => {
                if tx.send(n).is_err() {
                    return;
                }
            }
            Err(_) => return,
        }
    });

    // ---- first raise: changed, one member, one stream entry -----------------
    assert!(
        faults::raise(
            &mut bus,
            faults::CODE_RECOVERY_FAILED,
            faults::DESC_RECOVERY_FAILED
        ),
        "first raise must report the broker's change"
    );
    assert!(bus.set_has("internet:fault", "1").unwrap());
    assert_eq!(
        rx.recv_timeout(WAIT).unwrap(),
        Notification::SetChange {
            set: "internet:fault".into(),
            member: "1".into(),
            added: true,
        }
    );
    assert_eq!(
        rx.recv_timeout(WAIT).unwrap(),
        Notification::TopicEntry {
            topic: "events:faults".into(),
            seq: 1,
            payload: b"+\t1\tinternet".to_vec(),
        }
    );

    // ---- second raise: no change, no entry ----------------------------------
    assert!(
        !faults::raise(
            &mut bus,
            faults::CODE_RECOVERY_FAILED,
            "another trigger text"
        ),
        "raise is idempotent"
    );
    assert!(
        rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "a no-op raise must not emit a set change or stream entry"
    );

    // ---- a different fault with trigger text --------------------------------
    assert!(faults::raise(
        &mut bus,
        faults::CODE_MODEM_UNAVAILABLE,
        &faults::modem_unavailable("no response to DMS")
    ));
    assert_eq!(
        rx.recv_timeout(WAIT).unwrap(),
        Notification::SetChange {
            set: "internet:fault".into(),
            member: "2".into(),
            added: true,
        }
    );
    assert_eq!(
        rx.recv_timeout(WAIT).unwrap(),
        Notification::TopicEntry {
            topic: "events:faults".into(),
            seq: 2,
            payload: b"+\t2\tinternet".to_vec(),
        }
    );

    // ---- clear: removes and appends -----------------------------------------
    assert!(faults::clear(&mut bus, faults::CODE_RECOVERY_FAILED));
    assert!(!bus.set_has("internet:fault", "1").unwrap());
    assert!(bus.set_has("internet:fault", "2").unwrap());
    assert_eq!(
        rx.recv_timeout(WAIT).unwrap(),
        Notification::SetChange {
            set: "internet:fault".into(),
            member: "1".into(),
            added: false,
        }
    );
    assert_eq!(
        rx.recv_timeout(WAIT).unwrap(),
        Notification::TopicEntry {
            topic: "events:faults".into(),
            seq: 3,
            payload: b"-\t1\tinternet".to_vec(),
        }
    );

    // ---- clearing again, or a fault never raised, is a no-op ----------------
    assert!(!faults::clear(&mut bus, faults::CODE_RECOVERY_FAILED));
    assert!(!faults::clear(&mut bus, faults::CODE_GPS_UNAVAILABLE));
    assert!(
        rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "a no-op clear must not emit a set change or stream entry"
    );
    assert!(!bus.set_has("internet:fault", "1").unwrap());
    assert!(!bus.set_has("internet:fault", "3").unwrap());
}

/// A broker that is gone must not panic the service: both helpers report "not
/// changed", so the next tick raises the fault again.
#[test]
fn faults_fail_closed_when_the_broker_is_gone() {
    let broker = start_broker("broker-gone");
    let mut bus = connect(&broker.socket);
    drop(broker);
    assert!(!faults::raise(
        &mut bus,
        faults::CODE_MODEM_UNAVAILABLE,
        &faults::modem_unavailable("broker gone")
    ));
    assert!(!faults::clear(&mut bus, faults::CODE_MODEM_UNAVAILABLE));
}
