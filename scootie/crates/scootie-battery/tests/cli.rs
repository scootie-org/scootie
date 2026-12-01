//! The shipped binary's command line, exercised as a real process.
//!
//! Every case here exits before touching the bus or the PN7150, so the tests
//! need no broker and no hardware. The one case that reaches `run` uses a
//! nonexistent socket and must fail the connect.

use std::process::{Command, Output};

/// Unique per call as well as per process: the test harness runs these
/// concurrently and a coarse clock can repeat `as_nanos()`.
static NEXT_DIR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_scootie-battery"))
        .args(args)
        .output()
        .expect("spawn the scootie-battery binary")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn undefined_flag_exits_two_with_the_parse_error() {
    let out = run(&["--no-such-flag"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        stderr(&out).contains("flag provided but not defined"),
        "stderr: {}",
        stderr(&out)
    );
}

#[test]
fn a_value_flag_without_its_argument_exits_two() {
    let out = run(&["--socket"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        stderr(&out).contains("flag needs an argument"),
        "stderr: {}",
        stderr(&out)
    );
}

#[test]
fn an_invalid_boolean_value_exits_two() {
    let out = run(&["--battery1-active=maybe"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        stderr(&out).contains("invalid boolean value"),
        "stderr: {}",
        stderr(&out)
    );
}

#[test]
fn an_invalid_log_level_exits_two() {
    let out = run(&["--log-level=bogus"]);
    assert_eq!(out.status.code(), Some(2));
    // `--log-level` is the wrapper's flag (it must be applied before dispatch
    // and is stripped from the argv the applet sees), so the rejection message
    // is the wrapper's.
    assert!(
        stderr(&out).contains("invalid log level"),
        "stderr: {}",
        stderr(&out)
    );
}

#[test]
fn version_prints_the_version_and_exits_zero() {
    let out = run(&["--version"]);
    assert_eq!(out.status.code(), Some(0));
    let text = stdout(&out);
    assert!(
        text.starts_with("scootie-battery ") && text.trim().split(' ').count() == 2,
        "stdout: {text:?}"
    );
}

#[test]
fn help_prints_the_usage_and_exits_zero() {
    let out = run(&["--help"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        stdout(&out).contains("usage: scootie-battery"),
        "stdout: {:?}",
        stdout(&out)
    );
}

#[test]
fn a_positional_nonexistent_socket_fails_to_connect() {
    let socket = std::env::temp_dir().join(format!(
        "scootie-battery-cli-absent-{}-{}-{}.sock",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        NEXT_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    assert!(!socket.exists(), "precondition: the socket must not exist");
    let socket = socket.to_str().unwrap();

    let out = run(&[socket]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("cannot connect to"), "stderr: {err}");
    assert!(err.contains(socket), "stderr: {err}");
}

#[test]
fn debug_flag_is_accepted_and_removed_flags_are_rejected() {
    let out = run(&["--debug", "--version"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        stdout(&out).starts_with("scootie-battery "),
        "stdout: {:?}",
        stdout(&out)
    );

    for removed in [
        "-redis-server",
        "-redis-port",
        "-heartbeat-timeout",
        "-off-update-time",
        "-device0",
        "-device1",
        "-log0",
        "-log1",
        "-keep-active-on-seatbox-open",
    ] {
        let out = run(&[removed]);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected {removed} to be rejected"
        );
        assert!(
            stderr(&out).contains("flag provided but not defined"),
            "stderr for {removed}: {}",
            stderr(&out)
        );
    }
}

/// The binary against a real broker: it connects, starts the service (which
/// publishes `battery:0`), and stops cleanly on SIGTERM. The reader's first
/// `initialize` fails because the PN7150 paths do not exist here; that is the
/// reader's ordinary HAL-error path, not a startup abort.
#[test]
fn a_real_bus_runs_the_service_until_sigterm() {
    use std::io::{BufRead, BufReader};
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = NEXT_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "scootie-battery-cli-run-{}-{nanos}-{seq}",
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

    let mut child = Command::new(env!("CARGO_BIN_EXE_scootie-battery"))
        .arg("--socket")
        .arg(&socket)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn the scootie-battery binary");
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
                panic!("the service did not reach its run loop");
            }
        }
    }
    // `running` is logged just before the signal handlers are installed; this
    // settle keeps the SIGTERM out of that two-statement window.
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
