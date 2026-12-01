//! The shipped update binary against a real broker: SIGTERM reaches
//! `Service::stop` and exits 0. The cleanup itself is asserted in
//! `tests/stop.rs`; this covers the process wiring.
//!
//! No network is touched: the default automatic-check interval is 6 h and the
//! startup reconciliation against a host with no `/data/ota/install-state-*.json`
//! record reports an honest settled/missing state instead of fetching.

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
        "scootie-update-cli-sigterm-{}-{nanos}",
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

    let mut child = Command::new(env!("CARGO_BIN_EXE_scootie-update"))
        .arg("--socket")
        .arg(&socket)
        .arg("--component")
        .arg("mdb")
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the scootie-update binary");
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
            Ok(line) if line.contains("running") => break,
            Ok(_) => {}
            Err(_) => {
                let _ = child.kill();
                panic!("the service did not reach its loop");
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
