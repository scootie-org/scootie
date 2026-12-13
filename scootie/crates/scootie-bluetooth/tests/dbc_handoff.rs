//! Handing a verified DBC bundle to the dashboard controller's
//! update-service. The worker's blocking IO is a fake transport here; only the
//! state machine, the bus contract and the Dropbear SSH transfer command shape
//! are exercised.

use std::cell::Cell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;

use parking_lot::{Condvar, Mutex};
use std::time::Duration;

use scootie_bluetooth::ota::dbc_handoff::{
    await_reachable, ssh_transfer, CommandRunner, DbcHandoffError, Handoff, Transport,
    DBC_HEARTBEAT_INTERVAL_MS, DBC_OTA_DIR,
};
use scootie_bus::broker::{self, Broker, Val};
use scootie_bus::client::Client;
use scootie_bus::settings::Schema;
use scootie_bus::state_keys_capnp::StateKey;

// ------------------------------------------------------------------ fixtures

fn temp_dir(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    // The bus socket shares the 108-byte Unix path limit.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in tag.bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    let dir = std::env::temp_dir().join(format!(
        "dbch-{hash:016x}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct TestBus {
    dir: PathBuf,
    client: Client,
}

impl TestBus {
    fn new(tag: &str) -> TestBus {
        let dir = temp_dir(tag);
        let socket = dir.join("bus.sock");
        let broker = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
        broker.seed_settings().unwrap();
        let listener = broker::bind(&socket).unwrap();
        std::thread::spawn(move || {
            let _ = broker::serve(broker, listener);
        });
        TestBus {
            client: Client::connect(&socket).unwrap(),
            dir,
        }
    }
}

impl Drop for TestBus {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn drain(bus: &mut TestBus, queue: &str) -> Vec<String> {
    let mut out = Vec::new();
    while let Some(payload) = bus.client.queue_receive(queue, 5).unwrap() {
        out.push(String::from_utf8(payload).unwrap());
    }
    out
}

// --------------------------------------------------------------- fake worker

#[derive(Clone, Default)]
struct Records {
    transfers: Arc<Mutex<Vec<(PathBuf, String)>>>,
}

impl Records {
    fn transfers(&self) -> Vec<(PathBuf, String)> {
        self.transfers.lock().clone()
    }
}

struct Gate {
    open: Mutex<bool>,
    cv: Condvar,
}

impl Gate {
    fn open(&self) {
        *self.open.lock() = true;
        self.cv.notify_all();
    }
    fn wait(&self) {
        let mut open = self.open.lock();
        while !*open {
            self.cv.wait(&mut open);
        }
    }
}

/// A transport whose results the test dictates; `hold` keeps the worker in
/// `transfer` so the heartbeat cadence can be observed.
struct FakeTransport {
    probe_ok: bool,
    transfer_result: Result<(), String>,
    started: Option<Sender<()>>,
    hold: Option<Arc<Gate>>,
    rec: Records,
}

impl FakeTransport {
    fn ok(rec: Records) -> FakeTransport {
        FakeTransport {
            probe_ok: true,
            transfer_result: Ok(()),
            started: None,
            hold: None,
            rec,
        }
    }
}

impl Transport for FakeTransport {
    fn probe(&mut self) -> bool {
        self.probe_ok
    }
    fn transfer(&mut self, local: &Path, remote: &str) -> Result<(), DbcHandoffError> {
        if let Some(started) = &self.started {
            let _ = started.send(());
        }
        if let Some(gate) = &self.hold {
            gate.wait();
        }
        self.rec
            .transfers
            .lock()
            .push((local.to_path_buf(), remote.to_owned()));
        self.transfer_result
            .clone()
            .map_err(|detail| DbcHandoffError::Command {
                step: "ssh stream",
                detail,
            })
    }
}

fn bundle_file(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, b"dbc-bundle-bytes").unwrap();
    path
}

/// Poll the handoff until it queues something on `queue`.
fn poll_until_queued(handoff: &mut Handoff, bus: &mut TestBus, queue: &str) -> Vec<String> {
    let mut got = Vec::new();
    for _ in 0..400 {
        handoff.poll(&mut bus.client, 1_000);
        if let Some(payload) = bus.client.queue_receive(queue, 2).unwrap() {
            got.push(String::from_utf8(payload).unwrap());
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    got
}

// ------------------------------------------------------------ reachability

struct NeverProbe;

impl Transport for NeverProbe {
    fn probe(&mut self) -> bool {
        false
    }
    fn transfer(&mut self, _local: &Path, _remote: &str) -> Result<(), DbcHandoffError> {
        unreachable!("not reached")
    }
}

struct AlwaysProbe;

impl Transport for AlwaysProbe {
    fn probe(&mut self) -> bool {
        true
    }
    fn transfer(&mut self, _local: &Path, _remote: &str) -> Result<(), DbcHandoffError> {
        unreachable!("not reached")
    }
}

#[test]
fn boot_wait_times_out_on_the_virtual_clock() {
    let clock = Cell::new(0u64);
    let sleeps = Cell::new(0u32);
    let mut transport = NeverProbe;
    let err = await_reachable(
        &mut transport,
        Duration::from_secs(3),
        || Duration::from_millis(clock.get()),
        |d| {
            clock.set(clock.get() + d.as_millis() as u64);
            sleeps.set(sleeps.get() + 1);
        },
    )
    .unwrap_err();

    assert!(err.to_string().contains("not reachable"), "err={err}");
    // Probes at t=0,1,2: the loop stops at the deadline.
    assert_eq!(sleeps.get(), 3);
    assert_eq!(clock.get(), 3_000);
}

#[test]
fn boot_wait_returns_as_soon_as_the_dbc_answers() {
    let clock = Cell::new(0u64);
    let mut transport = AlwaysProbe;
    await_reachable(
        &mut transport,
        Duration::from_secs(180),
        || Duration::from_millis(clock.get()),
        |_| clock.set(clock.get() + 1),
    )
    .unwrap();
    assert_eq!(clock.get(), 0, "a reachable DBC is not slept on");
}

// ---------------------------------------------------------- state machine

#[test]
fn success_queues_update_from_file_without_completing_the_lock() {
    let mut bus = TestBus::new("ok");
    let dir = temp_dir("ok-bundle");
    let path = bundle_file(&dir, "scootie-dbc-1.2.3.swu");
    let rec = Records::default();
    let mut handoff = Handoff::new();

    handoff
        .start_with(
            &mut bus.client,
            0,
            &path,
            Box::new(FakeTransport::ok(rec.clone())),
        )
        .unwrap();
    assert_eq!(drain(&mut bus, "scooter:update"), vec!["start-dbc"]);
    assert!(handoff.running());

    let queued = poll_until_queued(&mut handoff, &mut bus, "scooter:update:dbc");
    assert_eq!(
        queued,
        vec![format!(
            "update-from-file:{DBC_OTA_DIR}/scootie-dbc-1.2.3.swu"
        )]
    );
    assert!(!handoff.running());

    // The lock stays held for update-service's own cycle: never complete-dbc.
    assert!(drain(&mut bus, "scooter:update").is_empty());
    let transfers = rec.transfers();
    assert_eq!(transfers.len(), 1);
    assert_eq!(transfers[0].0, path);
    assert_eq!(transfers[0].1, "/data/ota/dbc/scootie-dbc-1.2.3.swu");
}

#[test]
fn failure_releases_the_lock_and_reports_the_handoff_error() {
    let mut bus = TestBus::new("fail");
    let dir = temp_dir("fail-bundle");
    let path = bundle_file(&dir, "scootie-dbc-9.swu");
    let rec = Records::default();
    let mut transport = FakeTransport::ok(rec.clone());
    transport.transfer_result = Err("exit status 1".into());
    let mut handoff = Handoff::new();

    handoff
        .start_with(&mut bus.client, 0, &path, Box::new(transport))
        .unwrap();
    assert_eq!(drain(&mut bus, "scooter:update"), vec!["start-dbc"]);

    let queued = poll_until_queued(&mut handoff, &mut bus, "scooter:update");
    assert_eq!(queued, vec!["complete-dbc"]);
    assert!(drain(&mut bus, "scooter:update:dbc").is_empty());

    let hash = bus.client.state_get(StateKey::Ota).unwrap();
    assert_eq!(
        hash.get("error-message:dbc"),
        Some(&Val::Text(
            "handoff: transfer to DBC failed: ssh stream: exit status 1".to_owned()
        ))
    );
    assert_eq!(hash.get("status:dbc"), Some(&Val::Text("error".to_owned())));
    assert!(!handoff.running());
}

#[test]
fn heartbeats_arrive_every_five_minutes_while_the_worker_runs() {
    let mut bus = TestBus::new("heartbeat");
    let dir = temp_dir("heartbeat-bundle");
    let path = bundle_file(&dir, "scootie-dbc-hb.swu");
    let rec = Records::default();
    let gate = Arc::new(Gate {
        open: Mutex::new(false),
        cv: Condvar::new(),
    });
    let (started_tx, started_rx) = mpsc::channel();
    let mut transport = FakeTransport::ok(rec);
    transport.started = Some(started_tx);
    transport.hold = Some(gate.clone());
    let mut handoff = Handoff::new();

    handoff
        .start_with(&mut bus.client, 0, &path, Box::new(transport))
        .unwrap();
    started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker reached the transfer");

    assert_eq!(drain(&mut bus, "scooter:update"), vec!["start-dbc"]);

    // Just before the first deadline: nothing.
    handoff.poll(&mut bus.client, DBC_HEARTBEAT_INTERVAL_MS - 1);
    assert!(drain(&mut bus, "scooter:update").is_empty());

    // At the deadline and once more at the next one: one per interval.
    handoff.poll(&mut bus.client, DBC_HEARTBEAT_INTERVAL_MS);
    assert_eq!(drain(&mut bus, "scooter:update"), vec!["start-dbc"]);
    handoff.poll(&mut bus.client, DBC_HEARTBEAT_INTERVAL_MS + 1);
    assert!(drain(&mut bus, "scooter:update").is_empty());
    handoff.poll(&mut bus.client, DBC_HEARTBEAT_INTERVAL_MS * 2);
    assert_eq!(drain(&mut bus, "scooter:update"), vec!["start-dbc"]);

    gate.open();
    let queued = poll_until_queued(&mut handoff, &mut bus, "scooter:update:dbc");
    assert_eq!(queued.len(), 1);
    // Success: the heartbeat stops and the lock is left held.
    assert!(drain(&mut bus, "scooter:update").is_empty());
}

// ----------------------------------------------------------- transfer shapes

struct RecordingRunner {
    calls: Vec<(Vec<String>, Option<PathBuf>)>,
    results: VecDeque<Result<(), String>>,
}

impl CommandRunner for RecordingRunner {
    fn run(
        &mut self,
        program: &str,
        args: &[String],
        stdin_file: Option<&Path>,
    ) -> Result<(), DbcHandoffError> {
        let mut argv = vec![program.to_owned()];
        argv.extend_from_slice(args);
        self.calls.push((argv, stdin_file.map(Path::to_path_buf)));
        self.results
            .pop_front()
            .unwrap_or(Ok(()))
            .map_err(|detail| DbcHandoffError::Command {
                step: "command",
                detail,
            })
    }
}

#[test]
fn ssh_transfer_uses_dropbear_ssh_with_byte_count_verification_and_mv() {
    let dir = temp_dir("ssh-ok");
    let local = bundle_file(&dir, "scootie-dbc-1.swu");
    let expected_size = std::fs::metadata(&local).unwrap().len();
    let remote = "/data/ota/dbc/scootie-dbc-1.swu";
    let mut runner = RecordingRunner {
        calls: Vec::new(),
        results: VecDeque::new(),
    };
    ssh_transfer(&mut runner, &local, remote).unwrap();

    assert_eq!(
        runner.calls,
        vec![
            (
                vec![
                    "ssh".to_owned(),
                    "-y".to_owned(),
                    "-y".to_owned(),
                    "root@192.168.7.2".to_owned(),
                    "mkdir -p '/data/ota/dbc' && cat > '/data/ota/dbc/scootie-dbc-1.swu.part'"
                        .to_owned(),
                ],
                Some(local.clone()),
            ),
            (
                vec![
                    "ssh".to_owned(),
                    "-y".to_owned(),
                    "-y".to_owned(),
                    "root@192.168.7.2".to_owned(),
                    format!(
                        "[ \"$(wc -c < '/data/ota/dbc/scootie-dbc-1.swu.part')\" -eq {expected_size} ] && mv '/data/ota/dbc/scootie-dbc-1.swu.part' '/data/ota/dbc/scootie-dbc-1.swu'"
                    ),
                ],
                None,
            ),
        ]
    );
    for (argv, _) in &runner.calls {
        assert_ne!(argv[0], "scp", "must not rely on OpenSSH scp flags");
        assert!(
            !argv
                .iter()
                .any(|a| a.contains("StrictHostKeyChecking") || a.contains("UserKnownHostsFile")),
            "OpenSSH-only flags break Dropbear: {argv:?}"
        );
    }
}

#[test]
fn ssh_transfer_cleans_up_part_and_reports_which_step_failed() {
    let dir = temp_dir("ssh-fail");
    let local = bundle_file(&dir, "y.swu");
    let remote = "/data/ota/dbc/y.swu";

    let mut runner = RecordingRunner {
        calls: Vec::new(),
        results: VecDeque::from([Err("exit status 255".to_owned()), Ok(())]),
    };
    let err = ssh_transfer(&mut runner, &local, remote).unwrap_err();
    assert!(err.to_string().starts_with("ssh stream:"), "err={err}");
    assert_eq!(
        runner.calls.len(),
        2,
        "stream failure must clean up remote .part"
    );
    assert_eq!(
        runner.calls[1].0.last().map(String::as_str),
        Some("rm -f '/data/ota/dbc/y.swu.part'")
    );

    let mut runner = RecordingRunner {
        calls: Vec::new(),
        results: VecDeque::from([Ok(()), Err("exit status 1".to_owned()), Ok(())]),
    };
    let err = ssh_transfer(&mut runner, &local, remote).unwrap_err();
    assert!(err.to_string().starts_with("ssh verify:"), "err={err}");
    assert_eq!(
        runner.calls.len(),
        3,
        "verify failure must clean up remote .part"
    );
    assert_eq!(
        runner.calls[2].0.last().map(String::as_str),
        Some("rm -f '/data/ota/dbc/y.swu.part'")
    );
}

#[test]
fn ssh_transfer_rejects_unsafe_remote_paths() {
    let dir = temp_dir("ssh-unsafe");
    let local = bundle_file(&dir, "z.swu");
    for bad in ["", "/data/ota/dbc/a'b.swu", "/data/ota/dbc/a\nb.swu"] {
        let mut runner = RecordingRunner {
            calls: Vec::new(),
            results: VecDeque::new(),
        };
        let err = ssh_transfer(&mut runner, &local, bad).unwrap_err();
        assert!(
            err.to_string().contains("invalid remote path"),
            "bad={bad:?} err={err}"
        );
        assert!(runner.calls.is_empty(), "must reject before running ssh");
    }
}

#[test]
fn system_runner_supplies_empty_dropbear_password_env() {
    use scootie_bluetooth::ota::dbc_handoff::SystemRunner;
    let mut runner = SystemRunner;
    // Dropbear dbclient checks getenv("DROPBEAR_PASSWORD") != NULL; verify
    // SystemRunner defines it (even empty) so dbclient never calls getpass()
    // against a piped bundle on stdin.
    let res = runner.run(
        "/bin/sh",
        &[
            "-c".to_owned(),
            "[ \"${DROPBEAR_PASSWORD+set}\" = set ]".to_owned(),
        ],
        None,
    );
    assert!(res.is_ok(), "DROPBEAR_PASSWORD must be set: {res:?}");
}
