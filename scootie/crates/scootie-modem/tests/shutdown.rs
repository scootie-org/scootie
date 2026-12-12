//! End-to-end shutdown smoke: a real broker process plus the real
//! `scootie-modem` binary, exactly as the image starts them.
//!
//! While running, the service holds the `power:inhibits` marker so
//! power-manager cannot suspend mid-session; on `SIGTERM` the process must exit
//! within two seconds. This host has no GPIO, so physical power-off cannot be
//! confirmed and the inhibitor must remain. Successful power-off release is
//! covered by the service tests against a scripted device.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const INHIBIT: &str = "scootie-modem";
const SET: &str = "power:inhibits";

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .to_path_buf()
}

fn broker_binary() -> PathBuf {
    if let Some(p) = std::env::var_os("SCOOTIE_BROKER_BIN") {
        return PathBuf::from(p);
    }
    for prof in ["debug", "release"] {
        let p = workspace_root()
            .join("target")
            .join(prof)
            .join("scootie-broker");
        if p.is_file() {
            return p;
        }
    }
    panic!(
        "scootie-broker binary not found; repro: cargo build -p scootie-bus --bin scootie-broker"
    );
}

struct Child_(Child);

impl Drop for Child_ {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for<F: FnMut() -> bool>(what: &str, timeout: Duration, mut f: F) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for {what}");
}

#[test]
fn sigterm_exits_but_preserves_inhibitor_when_gpio_power_off_fails() {
    let dir = workspace_root()
        .join("target/test-tmp")
        .join(format!("shutdown-smoke-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("bus.sock");
    let settings = dir.join("settings.toml");
    let usage = dir.join("usage.txt");
    std::fs::write(&settings, "[scooter]\n").unwrap();

    let broker = Child_(
        Command::new(broker_binary())
            .arg("--socket")
            .arg(&socket)
            .arg("--settings-file")
            .arg(&settings)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start broker"),
    );
    wait_for("broker socket", Duration::from_secs(5), || socket.exists());

    let mut service = Child_(
        Command::new(env!("CARGO_BIN_EXE_scootie-modem"))
            .arg("--socket")
            .arg(&socket)
            .arg("--usage-path")
            .arg(&usage)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start scootie-modem"),
    );

    let mut bus = scootie_bus::client::Client::connect(&socket).expect("connect to broker");
    wait_for("modem inhibitor", Duration::from_secs(5), || {
        bus.set_has(SET, INHIBIT).unwrap_or(false)
    });
    assert!(
        service.0.try_wait().unwrap().is_none(),
        "service exited before SIGTERM"
    );

    // SAFETY: `kill` with a valid pid and SIGTERM; no memory is involved.
    unsafe {
        libc::kill(service.0.id() as libc::pid_t, libc::SIGTERM);
    }
    let sent = Instant::now();
    let status = loop {
        if let Some(s) = service.0.try_wait().unwrap() {
            break s;
        }
        if sent.elapsed() > Duration::from_secs(2) {
            panic!("scootie-modem did not exit within 2 s of SIGTERM");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "exit status {status:?}");
    assert!(
        sent.elapsed() < Duration::from_secs(2),
        "shutdown took {:?}",
        sent.elapsed()
    );

    // Unknown physical power state must not be reported as safe for suspend.
    assert!(
        bus.set_has(SET, INHIBIT).unwrap_or(false),
        "power:inhibits lost {INHIBIT} despite unconfirmed power-off"
    );
    drop(broker);
    let _ = std::fs::remove_dir_all(&dir);
}
