//! `scootie-battery` — the `battery-service` port.
//!
//! Monitors the two battery slots (`battery:0`, `battery:1`) over their NFC
//! readers and publishes pack state on the typed bus. Production uses one
//! independent worker per reader and a shared conservative admission decision.
//! NFC and bus I/O never run under the admission mutex. Reader timers use a
//! suspend-inclusive BOOTTIME clock and measure settling from action completion.
//! Virtual scenarios use the same FSM with explicit, globally interleaved
//! deadlines; they do not establish physical timing by themselves.
//!
//! Dual admission requires fresh raw paired measurements, stable low load,
//! bounded voltage difference and parked state. Established supplies retain
//! heartbeats; attempted ONs remain reserved until fresh OFF evidence. There
//! is no opt-out toggle and no admission of an additional pack during a ride.
//! `power-confirmed-off` is the suspend interlock, not UI `present` or cached
//! BMS state. New ONs publish its false value before touching the wire.
//!
//! ```text
//! let mut svc = Service::with_readers(cfg, readers);
//! svc.start(&mut bus, &mut dev);
//! svc.advance_to(now_ms, &mut bus, &mut dev);
//! svc.pump(&mut bus, &mut dev);
//! ```

pub mod admission;
pub mod bus;
pub mod config;
pub mod consts;
pub mod data;
pub mod device;
pub mod faults;
pub mod mirror;
pub mod reader;
pub mod service;

pub use reader::{Reader, VehicleState};
pub use service::Service;

// ---------------------------------------------------------------------------
// Applet entry point
// ---------------------------------------------------------------------------
//
// `scootie-battery` — the shipped service entry point.
//
// Connects to the scootie broker, runs the battery core on a real monotonic
// clock, and publishes `battery:0`/`battery:1` on the bus. Hardware NFC goes
// behind [`NfcDevice`]; the on-target backend is `scootie-pn7150` over
// `/dev/pn5xx_i2c0` and `/dev/pn5xx_i2c1`.

use crate::config::{Role, ServiceConfig};
use crate::device::{NfcDevice, NfcError, Tag};
use crate::reader::boottime_ms;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use scootie_pn7150::hal::Pn7150 as ReaderDev;
use scootie_pn7150::Error as PnError;

/// The two pack reader device paths.
const DEVICE_PATHS: [&str; 2] = ["/dev/pn5xx_i2c0", "/dev/pn5xx_i2c1"];

/// Absolute bound on one worker sleep. Inputs arrive by subscription now, so
/// the sleep is normally exactly the next reader/fault deadline; the cap only
/// bounds how long a silently dead subscription or a stale interlock
/// publication can go unnoticed.
const LIVENESS_CAP_MS: u64 = 60_000;

/// How long the bin may sleep before the next due work. A due/past deadline
/// wakes immediately (1 ms); otherwise the caller's cap applies.
fn sleep_budget(next_deadline: Option<u64>, now_ms: u64, cap_ms: u64) -> u64 {
    next_deadline
        .map(|due| due.saturating_sub(now_ms).clamp(1, cap_ms))
        .unwrap_or(cap_ms)
}

/// Map the reader's failure taxonomy onto the battery service's.
///
/// A wait timeout is treated as a HAL failure here so the service reinitialises
/// the reader.
fn map_err(e: PnError) -> NfcError {
    match e {
        PnError::Hal | PnError::Timeout => NfcError::Hal,
        PnError::Transient => NfcError::Transient,
        PnError::ArbiterBusy => NfcError::ArbiterBusy,
        PnError::TagDeparted => NfcError::TagDeparted,
        PnError::MultipleTags => NfcError::MultipleTags,
    }
}

/// The on-target PN7150 backend for the two pack readers.
struct Pn7150 {
    devs: [Option<ReaderDev>; 2],
}

impl Pn7150 {
    fn new() -> Pn7150 {
        Pn7150 { devs: [None, None] }
    }

    fn slot(&mut self, dev: usize) -> Result<&mut ReaderDev, NfcError> {
        self.devs
            .get_mut(dev)
            .and_then(|d| d.as_mut())
            .ok_or(NfcError::Hal)
    }
}

impl NfcDevice for Pn7150 {
    fn initialize(&mut self, dev: usize) -> Result<(), NfcError> {
        let path = *DEVICE_PATHS.get(dev).ok_or(NfcError::Hal)?;
        if self.devs[dev].is_none() {
            self.devs[dev] = Some(ReaderDev::open(path).map_err(map_err)?);
        }
        self.slot(dev)?.initialize().map_err(map_err)
    }

    fn deinitialize(&mut self, dev: usize) -> Result<(), NfcError> {
        // Drop a failed descriptor as well as resetting the controller. A
        // module/device rebind must be recoverable on the next initialize.
        if let Some(mut reader) = self.devs.get_mut(dev).and_then(Option::take) {
            reader.deinitialize();
        }
        Ok(())
    }

    fn start_discovery(&mut self, dev: usize, period_ms: u32) -> Result<(), NfcError> {
        let period = u16::try_from(period_ms).map_err(|_| NfcError::Hal)?;
        self.slot(dev)?.start_discovery(period).map_err(map_err)
    }

    fn stop_discovery(&mut self, dev: usize) -> Result<(), NfcError> {
        self.slot(dev)?.stop_discovery().map_err(map_err)
    }

    fn select_tag(&mut self, dev: usize, index: u32) -> Result<(), NfcError> {
        self.slot(dev)?.select_tag(index as usize).map_err(map_err)
    }

    fn detect_tags(&mut self, dev: usize) -> Result<Vec<Tag>, NfcError> {
        let tags = self.slot(dev)?.detect_tags().map_err(map_err)?;
        Ok(tags
            .into_iter()
            .map(|t| Tag {
                uid: t.id,
                t2t: t.protocol == scootie_pn7150::codec::Protocol::T2T,
            })
            .collect())
    }

    fn wait_event(&mut self, dev: usize, timeout_ms: u32) -> Result<bool, NfcError> {
        let reader = self.slot(dev)?;
        match reader.await_readable(Duration::from_millis(u64::from(timeout_ms))) {
            Ok(()) => Ok(true),
            // A quiet controller is not an error; a wedged one is.
            Err(PnError::Timeout) => Ok(false),
            Err(e) => Err(map_err(e)),
        }
    }

    fn read_binary(&mut self, dev: usize, address: u16) -> Result<Vec<u8>, NfcError> {
        self.slot(dev)?.read_binary(address).map_err(map_err)
    }

    fn write_binary(&mut self, dev: usize, address: u16, data: &[u8]) -> Result<(), NfcError> {
        self.slot(dev)?.write_binary(address, data).map_err(map_err)
    }
}

const USAGE: &str = "\
usage: scootie-battery [flags]

  --socket <path>           scootie bus socket (default: the platform default)
  --battery1-active         configure battery 1 as active (default: inactive)
  --disable-battery1        drop the battery 1 reader entirely (wins over
                            --battery1-active)
  --log-level, -l <level>   error/warn/info/debug/trace or 0-5 (default: info)
  --debug                   enable debug logging
  --version                 print the version and exit
  --help                    print this help and exit
";

fn usage_error(msg: &str) -> ! {
    eprintln!("scootie-battery: {msg}");
    eprint!("{USAGE}");
    std::process::exit(2);
}

/// Set from the signal handler; the main loop performs the stop.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

/// What the command line asked for.
enum Command {
    Run(RunOptions),
    Version,
    Help,
}

struct RunOptions {
    socket: String,
    debug: bool,
    battery1_active: bool,
    disable_battery1: bool,
}

/// The launch configuration's readers. A disabled slot is not constructed at
/// all, so it publishes no `battery:1` state and never opens its NFC device.
fn build_readers(opts: &RunOptions) -> Vec<Reader> {
    let mut readers = vec![Reader::new(0, Role::Active, true, 0)];
    if !opts.disable_battery1 {
        let role = if opts.battery1_active {
            Role::Active
        } else {
            Role::Inactive
        };
        // Active slots start enabled; inactive slots start disabled.
        readers.push(Reader::new(1, role, role == Role::Active, 0));
    }
    readers
}

fn bool_flag(inline: Option<&str>, name: &str) -> bool {
    match inline {
        None | Some("true") => true,
        Some("false") => false,
        Some(v) => usage_error(&format!("invalid boolean value {v:?} for -{name}")),
    }
}

fn parse_args(argv: &[String]) -> Command {
    let mut socket = scootie_bus::DEFAULT_SOCKET.to_string();
    let mut debug = false;
    let mut battery1_active = false;
    let mut disable_battery1 = false;
    let mut i = 1;
    while i < argv.len() {
        let arg = &argv[i];
        if !arg.starts_with('-') || arg == "-" {
            // The port's positional form names the bus socket.
            socket = arg.clone();
            i += 1;
            continue;
        }
        let name = arg.trim_start_matches('-');
        let (name, inline) = match name.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (name, None),
        };
        let take = |i: &mut usize| -> String {
            if let Some(v) = inline {
                return v.to_string();
            }
            *i += 1;
            match argv.get(*i) {
                Some(v) => v.clone(),
                None => usage_error(&format!("flag needs an argument: -{name}")),
            }
        };
        match name {
            "socket" => socket = take(&mut i),
            "version" => return Command::Version,
            "help" | "h" => return Command::Help,
            "debug" => debug = bool_flag(inline, name),
            "battery1-active" => battery1_active = bool_flag(inline, name),
            "disable-battery1" => disable_battery1 = bool_flag(inline, name),
            other => usage_error(&format!("flag provided but not defined: -{other}")),
        }
        i += 1;
    }

    Command::Run(RunOptions {
        socket,
        debug,
        battery1_active,
        disable_battery1,
    })
}

/// Run the `battery` applet. `args` is the full argv, `args[0]` being the applet
/// name; logging is already initialised by the caller.
pub fn applet_main(args: Vec<String>) -> i32 {
    match parse_args(&args) {
        Command::Version => println!("scootie-battery {}", env!("CARGO_PKG_VERSION")),
        Command::Help => print!("{USAGE}"),
        Command::Run(opts) => run(opts),
    }
    0
}

/// Connect one client and subscribe to every watched field. The mirror thread
/// retries this until the broker accepts the session.
fn subscribe_inputs(
    mirror: &crate::mirror::BusMirror,
    socket: &str,
) -> Result<scootie_bus::client::Client, String> {
    let mut bus = scootie_bus::client::Client::connect(std::path::Path::new(socket))
        .map_err(|error| format!("cannot connect to {socket}: {error}"))?;
    mirror
        .subscribe(&mut bus)
        .map_err(|error| format!("cannot subscribe: {error}"))?;
    Ok(bus)
}

fn run(opts: RunOptions) {
    if opts.debug {
        log::set_max_level(log::LevelFilter::Debug);
    }
    let readers = build_readers(&opts);
    let admission = crate::admission::Admission::new();
    // Configure both slots before either thread can attempt an ON. Each worker
    // owns a descriptor set and bus session: a slow/missing reader cannot delay
    // the other pack's heartbeat. The shared mutex covers pure decisions only.
    for reader in &readers {
        admission
            .lock()
            .unwrap()
            .configure(reader.index, reader.role == Role::Active);
    }
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }
    let origin = boottime_ms();
    // One subscription connection feeds both workers, avoiding periodic polling
    // on an idle scooter.
    let mirror = crate::mirror::BusMirror::new();
    {
        let mirror = mirror.clone();
        let socket = opts.socket.clone();
        std::thread::Builder::new()
            .name("battery-inputs".into())
            .spawn(move || {
                while !SHUTDOWN.load(Ordering::SeqCst) {
                    match subscribe_inputs(&mirror, &socket) {
                        // `run` only returns once the socket is unusable.
                        Ok(bus) => mirror.run(bus),
                        Err(error) => log::error!("battery inputs: {error}"),
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
            })
            .expect("spawn battery input subscriber");
    }
    let mut workers = Vec::new();
    let mut next_wake: Vec<Arc<AtomicU64>> = Vec::new();
    for mut reader in readers {
        let socket = opts.socket.clone();
        let admission = admission.clone();
        let mirror = mirror.clone();
        let index = reader.index;
        reader.use_boottime(origin);
        let wake = Arc::new(AtomicU64::new(boottime_ms().saturating_sub(origin)));
        next_wake.push(wake.clone());
        workers.push(
            std::thread::Builder::new()
                .name(format!("battery-{index}"))
                .spawn(move || {
                    let mut bus =
                        match scootie_bus::client::Client::connect(std::path::Path::new(&socket)) {
                            Ok(bus) => bus,
                            Err(error) => {
                                log::error!("battery {index}: cannot connect to {socket}: {error}");
                                std::process::exit(1);
                            }
                        };
                    let mut service = Service::with_readers(ServiceConfig::default(), vec![reader]);
                    service.share_admission(admission);
                    let mut dev = Pn7150::new();
                    service.start(&mut bus, &mut dev);
                    // The mirror may have been seeded before this worker
                    // started; apply it once so no input is missed. Read the
                    // generation first: a delta arriving after the snapshot is
                    // then re-applied next pass instead of being skipped.
                    let mut seen = mirror.generation();
                    service.apply_inputs(&mirror.snapshot(), &mut bus, &mut dev);
                    log::info!("battery {index}: running");
                    loop {
                        if SHUTDOWN.load(Ordering::SeqCst) {
                            service.stop(&mut bus, &mut dev);
                            break;
                        }
                        // Input evidence precedes activation decisions. Bounded bus
                        // failure preserves established supply but blocks new ONs.
                        let gen = mirror.generation();
                        if gen != seen {
                            let inputs = mirror.snapshot();
                            seen = gen;
                            service.apply_inputs(&inputs, &mut bus, &mut dev);
                        }
                        service.advance_to(
                            boottime_ms().saturating_sub(origin),
                            &mut bus,
                            &mut dev,
                        );
                        // A reconnect drops the published suspend interlock, so
                        // republish it before sleeping on the reader deadline.
                        service.refresh_power_state(&mut bus, &mut dev);
                        let now = boottime_ms().saturating_sub(origin);
                        let cap = if service.needs_refresh(&bus) {
                            250
                        } else {
                            LIVENESS_CAP_MS
                        };
                        let sleep = sleep_budget(service.next_deadline(), now, cap);
                        // Publish the wake time before blocking: the supervisor
                        // treats a pass past its own deadline as a stall.
                        wake.store(now + sleep, Ordering::Relaxed);
                        // Do not advance `seen` here: the top of the loop
                        // compares `mirror.generation() != seen` to apply any
                        // delta that woke us from `wait`.
                        let _ = mirror.wait(seen, Duration::from_millis(sleep));
                    }
                })
                .expect("spawn battery reader worker"),
        );
    }
    // Worker liveness watchdog: a worker that stops making passes is a dead
    // battery monitor even if its thread has not returned, so exit for the
    // supervisor to restart. A legitimately long sleep (e.g., an inactive slot
    // waiting out its 30 min off update) sets a far deadline and is not a stall.
    let mut stalled_checks = 0u64;
    while !SHUTDOWN.load(Ordering::SeqCst) {
        if workers.iter().any(|worker| worker.is_finished()) {
            log::error!("battery reader worker terminated unexpectedly");
            std::process::exit(1);
        }
        let now = boottime_ms().saturating_sub(origin);
        let late = next_wake
            .iter()
            .any(|wake| now > wake.load(Ordering::Relaxed) + LIVENESS_CAP_MS);
        stalled_checks = if late { stalled_checks + 250 } else { 0 };
        if stalled_checks >= LIVENESS_CAP_MS {
            log::error!("battery reader workers stalled past their deadline");
            std::process::exit(1);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    for worker in workers {
        // A worker panic is a process failure, never a silently dead battery.
        if worker.join().is_err() {
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/bin/scootie-battery.rs"]
mod bin_tests;
