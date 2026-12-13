//! The DBC handoff: a verified dashboard-controller bundle is copied to the
//! DBC and queued with its own update-service.
//!
//! The sequence and its lock protocol mirror the vehicle's DBC update flow:
//!
//! 1. `start-dbc` on `scooter:update` claims the DBC update lock; the request
//!    is repeated every five minutes as a watchdog heartbeat.
//! 2. Wait for the DBC to boot and answer on SSH.
//! 3. Stream the bundle to `/data/ota/dbc/<name>` over Dropbear SSH (`ssh -y -y`
//!    into `<remote>.part`, far-side byte-count check, then atomic `mv`).
//! 4. `update-from-file:<dbc path>` on `scooter:update:dbc` hands the install
//!    to the DBC's update-service, which reports into the shared `ota` hash
//!    under `:dbc` fields.
//! 5. Stop heartbeating *without* `complete-dbc`: update-service runs its own
//!    start/complete cycle, and releasing the lock here would let the vehicle
//!    cut DBC power mid-handoff.
//!
//! A failure releases the lock with `complete-dbc` and writes `status:dbc` /
//! `error-message:dbc` so the phone sees the failure through the same relay as
//! a real install error.
//!
//! The transfer is blocking (minutes of boot and upload time), so it runs in a
//! worker thread. The lock, the heartbeat and every bus write stay in the
//! service loop; the worker only reports progress and its result.

use std::fmt;
use std::fs::File;
use std::io;
use std::net::{AddrParseError, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use scootie_bus::broker::Val;
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;

/// The dashboard controller's address on the internal network.
pub const DBC_ADDR: &str = "192.168.7.2";
pub const DBC_SSH_PORT: u16 = 22;
/// Remote directory where transferred DBC bundles land.
pub const DBC_OTA_DIR: &str = "/data/ota/dbc";

/// The DBC may have to power on and boot before SSH answers.
pub const DBC_BOOT_TIMEOUT_MS: u64 = 3 * 60 * 1000;
/// The lock watchdog expects a heartbeat at this cadence.
pub const DBC_HEARTBEAT_INTERVAL_MS: u64 = 5 * 60 * 1000;

const LOCK_QUEUE: &str = "scooter:update";
const DBC_QUEUE: &str = "scooter:update:dbc";

/// Typed error for DBC bundle handoff operations.
#[derive(Debug)]
pub enum DbcHandoffError {
    AlreadyRunning,
    Bus(String),
    SpawnWorker(io::Error),
    InvalidBundlePath(PathBuf),
    InvalidRemotePath(String),
    InvalidAddress {
        addr: String,
        source: AddrParseError,
    },
    Unreachable {
        budget_secs: u64,
    },
    Io {
        context: String,
        source: io::Error,
    },
    Command {
        step: &'static str,
        detail: String,
    },
    Transfer(String),
}

impl fmt::Display for DbcHandoffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning => f.write_str("a DBC handoff is already running"),
            Self::Bus(msg) => f.write_str(msg),
            Self::SpawnWorker(err) => write!(f, "starting the DBC handoff worker: {err}"),
            Self::InvalidBundlePath(path) => {
                write!(f, "bundle path has no file name: {}", path.display())
            }
            Self::InvalidRemotePath(remote) => write!(f, "invalid remote path: {remote:?}"),
            Self::InvalidAddress { addr, source } => {
                write!(f, "invalid DBC address {addr:?}: {source}")
            }
            Self::Unreachable { budget_secs } => {
                write!(f, "DBC not reachable within {budget_secs}s")
            }
            Self::Io { context, source } => write!(f, "{context}: {source}"),
            Self::Command { step, detail } => write!(f, "{step}: {detail}"),
            Self::Transfer(detail) => write!(f, "transfer to DBC failed: {detail}"),
        }
    }
}

impl std::error::Error for DbcHandoffError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::SpawnWorker(err) | Self::Io { source: err, .. } => Some(err),
            Self::InvalidAddress { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// The blocking effects of a handoff, injectable so the state machine and the
/// request shapes are host-testable without a DBC.
pub trait Transport: Send {
    /// One TCP connect attempt to the DBC's SSH port.
    fn probe(&mut self) -> bool;
    /// Copy `local` to `remote` on the DBC over Dropbear SSH.
    fn transfer(&mut self, local: &Path, remote: &str) -> Result<(), DbcHandoffError>;
}

/// Progress the worker reports to the service loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    WaitingForDbc,
    Transferring,
}

/// One worker message: a phase change or the final result (the remote path).
#[derive(Debug)]
pub enum Event {
    Phase(Phase),
    Done(Result<String, DbcHandoffError>),
}

/// The handoff state in the service loop: at most one worker, its heartbeat
/// cadence and the channel that carries its result.
pub struct Handoff {
    worker: Option<Worker>,
    /// When the next `start-dbc` heartbeat is due.
    next_heartbeat_ms: u64,
    /// Builds the worker's transport; the board uses [`SystemTransport`].
    make: Box<dyn Fn() -> Box<dyn Transport + Send> + Send>,
}

struct Worker {
    rx: Receiver<Event>,
    /// Kept only to detach cleanly; the result arrives over `rx`.
    _handle: thread::JoinHandle<()>,
}

impl Default for Handoff {
    fn default() -> Self {
        Handoff::new()
    }
}

impl Handoff {
    pub fn new() -> Handoff {
        Handoff::with_transport(Box::new(|| Box::new(SystemTransport)))
    }

    /// Build the handoff's transports with an injected implementation.
    pub fn with_transport(make: Box<dyn Fn() -> Box<dyn Transport + Send> + Send>) -> Handoff {
        Handoff {
            worker: None,
            next_heartbeat_ms: 0,
            make,
        }
    }

    /// A handoff is in flight.
    pub fn running(&self) -> bool {
        self.worker.is_some()
    }

    /// Claim the DBC update lock and start the transfer worker.
    ///
    /// A claim failure is reported like any other handoff failure and returns
    /// `Ok`: the phone has already been told the install was queued, and the
    /// `ota` fields carry the failure to it.
    pub fn start(
        &mut self,
        bus: &mut Client,
        now_ms: u64,
        path: &Path,
    ) -> Result<(), DbcHandoffError> {
        let transport = (self.make)();
        self.start_with(bus, now_ms, path, transport)
    }

    /// [`Handoff::start`] with an injected transport.
    pub fn start_with(
        &mut self,
        bus: &mut Client,
        now_ms: u64,
        path: &Path,
        transport: Box<dyn Transport + Send>,
    ) -> Result<(), DbcHandoffError> {
        if self.worker.is_some() {
            return Err(DbcHandoffError::AlreadyRunning);
        }
        if let Err(e) = claim(bus) {
            report_failure(bus, &format!("claiming DBC update lock: {e}"));
            return Ok(());
        }

        let path = path.to_path_buf();
        let (tx, rx) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("dbc-handoff".to_owned())
            .spawn(move || {
                let result = deliver(transport, &path, &tx);
                let _ = tx.send(Event::Done(result));
            })
            .map_err(DbcHandoffError::SpawnWorker)?;
        self.worker = Some(Worker {
            rx,
            _handle: handle,
        });
        self.next_heartbeat_ms = now_ms.saturating_add(DBC_HEARTBEAT_INTERVAL_MS);
        Ok(())
    }

    /// Drain the worker and heartbeat the lock while it runs. Called from the
    /// service clock advance, so it never blocks.
    pub fn poll(&mut self, bus: &mut Client, now_ms: u64) {
        let Some(worker) = self.worker.as_ref() else {
            return;
        };
        let mut done = None;
        while let Ok(event) = worker.rx.try_recv() {
            match event {
                Event::Phase(Phase::WaitingForDbc) => {
                    log::info!("OTA: waiting for DBC to become reachable");
                }
                Event::Phase(Phase::Transferring) => {
                    log::info!("OTA: transferring bundle to the DBC");
                }
                Event::Done(result) => {
                    done = Some(result);
                    break;
                }
            }
        }
        if let Some(result) = done {
            self.worker = None;
            self.finish(bus, result);
            return;
        }
        if now_ms >= self.next_heartbeat_ms {
            if let Err(e) = claim(bus) {
                log::warn!("OTA: DBC lock heartbeat failed: {e}");
            }
            self.next_heartbeat_ms = self
                .next_heartbeat_ms
                .saturating_add(DBC_HEARTBEAT_INTERVAL_MS);
        }
    }

    /// Queue the install on success, or release the lock and report on failure.
    fn finish(&mut self, bus: &mut Client, result: Result<String, DbcHandoffError>) {
        match result {
            Ok(remote) => {
                let request = format!("update-from-file:{remote}");
                if let Err(e) = bus.queue_send(DBC_QUEUE, request.as_bytes()) {
                    report_failure(bus, &format!("queueing DBC install: {e}"));
                } else {
                    log::info!("OTA: DBC install queued ({remote})");
                }
            }
            Err(e) => {
                log::error!("OTA: DBC handoff failed: {e}");
                report_failure(bus, &e.to_string());
            }
        }
    }
}

/// `start-dbc` claims the lock and doubles as its heartbeat.
fn claim(bus: &mut Client) -> Result<(), DbcHandoffError> {
    bus.queue_send(LOCK_QUEUE, b"start-dbc")
        .map_err(|e| DbcHandoffError::Bus(e.to_string()))
}

/// Release the lock and surface the failure through the `ota` hash the install
/// watcher already relays to the phone.
fn report_failure(bus: &mut Client, error: &str) {
    if let Err(e) = bus.queue_send(LOCK_QUEUE, b"complete-dbc") {
        log::warn!("OTA: releasing DBC update lock failed: {e}");
    }
    let fields = [
        (
            "error-message:dbc".to_owned(),
            Val::Text(format!("handoff: {error}")),
        ),
        ("status:dbc".to_owned(), Val::Text("error".to_owned())),
    ];
    if let Err(e) = bus.state_push(StateKey::Ota, &fields) {
        log::warn!("OTA: reporting DBC handoff failure failed: {e}");
    }
}

/// The worker body: wait for the DBC, then transfer.
fn deliver(
    mut transport: Box<dyn Transport + Send>,
    path: &Path,
    tx: &Sender<Event>,
) -> Result<String, DbcHandoffError> {
    let _ = tx.send(Event::Phase(Phase::WaitingForDbc));
    let start = Instant::now();
    await_reachable(
        transport.as_mut(),
        Duration::from_millis(DBC_BOOT_TIMEOUT_MS),
        || start.elapsed(),
        thread::sleep,
    )?;

    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| DbcHandoffError::InvalidBundlePath(path.to_path_buf()))?;
    let remote = format!("{DBC_OTA_DIR}/{name}");

    let _ = tx.send(Event::Phase(Phase::Transferring));
    transport
        .transfer(path, &remote)
        .map_err(|e| DbcHandoffError::Transfer(e.to_string()))?;
    Ok(remote)
}

/// Wait up to `budget` for the DBC to answer, retrying every second. The clock
/// and the sleep are injected so the deadline is testable without waiting.
pub fn await_reachable(
    transport: &mut dyn Transport,
    budget: Duration,
    mut now: impl FnMut() -> Duration,
    mut sleep: impl FnMut(Duration),
) -> Result<(), DbcHandoffError> {
    let deadline = now() + budget;
    while now() < deadline {
        if transport.probe() {
            return Ok(());
        }
        sleep(Duration::from_secs(1));
    }
    Err(DbcHandoffError::Unreachable {
        budget_secs: budget.as_secs(),
    })
}

// ------------------------------------------------------------ real transport

/// The board's transport: TCP probe on SSH, then Dropbear `ssh -y -y` stream.
pub struct SystemTransport;

impl Transport for SystemTransport {
    fn probe(&mut self) -> bool {
        match socket(DBC_ADDR, DBC_SSH_PORT) {
            Ok(addr) => TcpStream::connect_timeout(&addr, Duration::from_secs(2)).is_ok(),
            Err(e) => {
                log::error!("OTA: DBC probe address error: {e}");
                false
            }
        }
    }

    fn transfer(&mut self, local: &Path, remote: &str) -> Result<(), DbcHandoffError> {
        ssh_transfer(&mut SystemRunner, local, remote)
    }
}

fn socket(host: &str, port: u16) -> Result<SocketAddr, DbcHandoffError> {
    // The DBC is always reached by its fixed IPv4 address.
    let addr = format!("{host}:{port}");
    addr.parse()
        .map_err(|source| DbcHandoffError::InvalidAddress { addr, source })
}

/// Runs the transfer's external commands; injectable so argv and stdin wiring
/// are host-testable without a DBC.
pub trait CommandRunner {
    fn run(
        &mut self,
        program: &str,
        args: &[String],
        stdin_file: Option<&Path>,
    ) -> Result<(), DbcHandoffError>;
}

pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run(
        &mut self,
        program: &str,
        args: &[String],
        stdin_file: Option<&Path>,
    ) -> Result<(), DbcHandoffError> {
        let mut cmd = Command::new(program);
        cmd.args(args);
        // Supply an explicit empty password to Dropbear's dbclient so it never
        // falls back to getpass() on stdin (which under s6 has no /dev/tty and
        // would eat leading bytes of the piped bundle file, truncating the upload).
        if std::env::var_os("DROPBEAR_PASSWORD").is_none() {
            cmd.env("DROPBEAR_PASSWORD", "");
        }
        match stdin_file {
            Some(path) => {
                let file = File::open(path).map_err(|source| DbcHandoffError::Io {
                    context: format!("opening {}", path.display()),
                    source,
                })?;
                cmd.stdin(Stdio::from(file));
            }
            None => {
                cmd.stdin(Stdio::null());
            }
        }
        let output = cmd.output().map_err(|source| DbcHandoffError::Io {
            context: program.to_owned(),
            source,
        })?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(DbcHandoffError::Command {
            step: "command",
            detail: format!("{program}: {} ({})", output.status, stderr.trim()),
        })
    }
}

/// Transfer `local` to `remote` on the DBC over Dropbear SSH (`ssh -y -y`,
/// matching `scootie-link::put`'s `dbc_put` contract):
/// 1. `mkdir -p '<dir>' && cat > '<remote>.part'` with `local` piped on stdin.
/// 2. Verify the far-side byte count matches `local` and atomically `mv`
///    `'<remote>.part'` to `'<remote>'` (cleaning up `.part` on failure).
pub fn ssh_transfer(
    runner: &mut dyn CommandRunner,
    local: &Path,
    remote: &str,
) -> Result<(), DbcHandoffError> {
    if remote.is_empty()
        || remote.contains('\'')
        || remote.contains('\n')
        || remote.contains('\r')
        || remote.contains('\0')
    {
        return Err(DbcHandoffError::InvalidRemotePath(remote.to_owned()));
    }
    let size = std::fs::metadata(local)
        .map_err(|source| DbcHandoffError::Io {
            context: format!("stat {}", local.display()),
            source,
        })?
        .len();
    let dir = remote.rsplit_once('/').map(|(dir, _)| dir).unwrap_or(".");
    let part = format!("{remote}.part");
    let target = format!("root@{DBC_ADDR}");

    let stream_args = vec![
        "-y".to_owned(),
        "-y".to_owned(),
        target.clone(),
        format!("mkdir -p '{dir}' && cat > '{part}'"),
    ];
    if let Err(e) = runner.run("ssh", &stream_args, Some(local)) {
        let _ = runner.run(
            "ssh",
            &[
                "-y".to_owned(),
                "-y".to_owned(),
                target,
                format!("rm -f '{part}'"),
            ],
            None,
        );
        return Err(DbcHandoffError::Command {
            step: "ssh stream",
            detail: e.to_string(),
        });
    }

    let verify_args = vec![
        "-y".to_owned(),
        "-y".to_owned(),
        target.clone(),
        format!("[ \"$(wc -c < '{part}')\" -eq {size} ] && mv '{part}' '{remote}'"),
    ];
    if let Err(e) = runner.run("ssh", &verify_args, None) {
        let _ = runner.run(
            "ssh",
            &[
                "-y".to_owned(),
                "-y".to_owned(),
                target,
                format!("rm -f '{part}'"),
            ],
            None,
        );
        return Err(DbcHandoffError::Command {
            step: "ssh verify",
            detail: e.to_string(),
        });
    }
    Ok(())
}
