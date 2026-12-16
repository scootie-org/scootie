//! The shipped telemetry binary against a real broker: SIGTERM reaches
//! `Service::stop` and exits 0. The link close itself is asserted in
//! `tests/stop.rs`; this covers the process wiring.
//!
//! An invalid endpoint fails before networking. Logging must not expose its
//! embedded credential/query text or the configured authentication token.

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
        "scootie-telemetry-cli-sigterm-{}-{nanos}",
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

    let mut child = Command::new(env!("CARGO_BIN_EXE_scootie-telemetry"))
        .arg("--socket")
        .arg(&socket)
        .args([
            "--log-level",
            "debug",
            "--server-url",
            "https://user:secret-url@127.0.0.1/path?token=secret-query",
            "--token",
            "secret-token",
            "--identifier",
            "secret-identifier",
        ])
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the scootie-telemetry binary");
    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut logs = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(line) => {
                let failed = line.contains("connection attempt failed");
                logs.push(line);
                if failed {
                    break;
                }
            }
            Err(_) => {
                let _ = child.kill();
                panic!("the service did not reach its loop");
            }
        }
    }
    // The first connection attempt runs after signal handlers are installed.
    assert!(logs
        .iter()
        .any(|line| line.contains("INFO") && line.contains("service running")));
    assert!(logs
        .iter()
        .any(|line| line.contains("WARN") && line.contains("endpoint configuration")));
    assert!(
        !logs.iter().any(|line| line.contains("secret-")),
        "credentials leaked: {logs:?}"
    );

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
    logs.extend(rx.try_iter());
    assert!(
        !logs.iter().any(|line| line.contains("secret-")),
        "credentials leaked: {logs:?}"
    );
    let silent = Command::new(env!("CARGO_BIN_EXE_scootie-telemetry"))
        .arg("--socket")
        .arg(&socket)
        .args(["-log", "0", "--config"])
        .arg(dir.join("missing-config"))
        .output()
        .unwrap();
    assert_eq!(silent.status.code(), Some(2));
    assert!(
        silent.stderr.is_empty(),
        "off logging produced output: {silent:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
