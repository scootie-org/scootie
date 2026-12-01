//! The shipped binary against a real broker: it reaches its loop, accepts
//! SIGTERM and exits 0 after `Service::stop` ran. This is the process-level half
//! of `system.Shutdown()` (`core/system.go:2159`); the cleanup itself is
//! asserted in `service.rs::stop_turns_every_output_off_and_disarms_every_timer`
//! against the scripted device.
//!
//! No board is present here, so `BoardHardware::open()` yields the
//! "every line fails" backend the service already models; that is the same host
//! path the vehicle harness runs on.

use std::io::{BufRead, BufReader, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

#[test]
fn the_binary_notifies_ready_after_initialization_and_exits_zero_on_sigterm() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "scootie-vehicle-cli-sigterm-{}-{nanos}",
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

    let mut fds = [-1; 2];
    // SAFETY: pipe2 initializes the two descriptors; each is owned once below.
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    let mut readiness = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let writer = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    let write_fd = writer.as_raw_fd();
    let mut command = Command::new(env!("CARGO_BIN_EXE_scootie-vehicle"));
    command
        .arg("--socket")
        .arg(&socket)
        .arg("--notify-ready")
        .stderr(Stdio::piped());
    // SAFETY: only async-signal-safe descriptor operations run before exec.
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(write_fd, 3) == -1 || libc::fcntl(3, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().expect("spawn the scootie-vehicle binary");
    drop(writer);
    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });

    let mut pollfd = libc::pollfd {
        fd: readiness.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // A missing notification must fail promptly instead of hanging the suite.
    if unsafe { libc::poll(&mut pollfd, 1, 10_000) } <= 0 {
        let _ = child.kill();
        panic!("vehicle startup never notified s6");
    }
    let mut byte = [0];
    readiness.read_exact(&mut byte).unwrap();
    assert_eq!(&byte, b"\n");
    assert_eq!(
        readiness.read(&mut byte).unwrap(),
        0,
        "notification pipe must close"
    );
    let mut client = scootie_bus::client::Client::connect(&socket).unwrap();
    let state = client
        .state_get(scootie_bus::state_keys_capnp::StateKey::Vehicle)
        .unwrap();
    assert!(
        state.contains_key("state"),
        "readiness preceded vehicle initialization"
    );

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
    // Readiness is sent after installing handlers, so no settling sleep is needed.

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
