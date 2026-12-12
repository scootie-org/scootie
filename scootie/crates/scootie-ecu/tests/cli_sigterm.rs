//! The shipped binary against a real broker: SIGTERM makes it run
//! `Service::stop` (CAN socket closed, frame-summary deadline disarmed) and
//! exit 0. The socket close itself is asserted in
//! `src/backend/reconnect.rs::shutdown_closes_the_socket_and_stays_closed`
//! against the scripted transport; this test covers the process signal wiring.
//!
//! No CAN interface is needed: the reconnect wrapper treats a missing interface
//! as an outage and keeps running, which is the service's normal host path.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

#[test]
fn the_binary_exits_zero_on_sigterm() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-ecu-cli-sigterm-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");

    let broker = scootie_bus::broker::Broker::new(
        scootie_bus::settings::Schema::load(),
        dir.join("settings.toml"),
    );
    broker.seed_settings().unwrap();
    let listener = scootie_bus::broker::bind(&socket).unwrap();
    let broker = Arc::new(broker);
    std::thread::spawn(move || {
        let _ = scootie_bus::broker::serve(broker, listener);
    });

    let mut child = Command::new(env!("CARGO_BIN_EXE_scootie-ecu"))
        .arg("--socket")
        .arg(&socket)
        .arg("--can-device")
        .arg("scootie-no-such-can0")
        .arg("--odometer-file")
        .arg(dir.join("odometer"))
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the scootie-ecu binary");
    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(line) if line.contains("running") => {
                assert!(
                    line.starts_with("INFO "),
                    "startup uses configured leveled stderr: {line}"
                );
                break;
            }
            Ok(_) => {}
            Err(_) => {
                let _ = child.kill();
                panic!("the service did not reach its run loop");
            }
        }
    }
    // "running" is printed just before the handlers are installed.
    std::thread::sleep(Duration::from_millis(50));

    let rc = unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(rc, 0, "failed to signal the service");

    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "the service did not exit after SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success(), "exit status: {status:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn log_level_filters_real_process_stderr_without_consuming_socket_arguments() {
    let absent =
        std::env::temp_dir().join(format!("scootie-ecu-absent-{}.sock", std::process::id()));
    for level in ["error", "0"] {
        let output = Command::new(env!("CARGO_BIN_EXE_scootie-ecu"))
            .arg("--socket")
            .arg(&absent)
            .args(["-l", level])
            .output()
            .expect("launch ECU logger test");
        assert!(!output.status.success());
        assert!(output.stdout.is_empty(), "service logs belong on stderr");
        let stderr = String::from_utf8_lossy(&output.stderr);
        if level == "0" {
            assert!(stderr.is_empty(), "off level leaked: {stderr}");
        } else {
            assert!(stderr.starts_with("ERROR "), "{stderr}");
            assert!(
                stderr.contains(&absent.display().to_string()),
                "log flag replaced socket: {stderr}"
            );
            assert!(!stderr.contains("INFO "));
        }
    }
}
