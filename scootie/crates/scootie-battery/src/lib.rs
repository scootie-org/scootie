//! `scootie-battery` — battery slot monitor and admission service.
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
use scootie_bus::broker::Val;
use scootie_bus::sleep_budget;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::sys::{boottime_ms, install_shutdown_stop, monotonic_ms};
use scootie_bus::StopHandle;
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

/// Interval between watchdog checks and threshold for detecting suspend resume.
const WATCHDOG_INTERVAL_MS: u64 = 5_000;
const SUSPEND_RESUME_THRESHOLD_MS: u64 = 1_000;

/// Pure watchdog state for worker liveness (`CLOCK_MONOTONIC`) and suspend
/// resume detection (`CLOCK_BOOTTIME - CLOCK_MONOTONIC`).
struct WatchdogState {
    mono_origin: u64,
    last_suspend_offset: u64,
    stalled_ms: u64,
}

#[derive(Debug, PartialEq, Eq)]
struct WatchdogStep {
    resumed_from_suspend: bool,
    stalled: bool,
}

impl WatchdogState {
    fn new(boot_ms: u64, mono_ms: u64) -> Self {
        Self {
            mono_origin: mono_ms,
            last_suspend_offset: boot_ms.saturating_sub(mono_ms),
            stalled_ms: 0,
        }
    }

    fn check(&mut self, boot_ms: u64, mono_ms: u64, next_wakes: &[u64]) -> WatchdogStep {
        let offset = boot_ms.saturating_sub(mono_ms);
        let resumed_from_suspend =
            if offset.saturating_sub(self.last_suspend_offset) > SUSPEND_RESUME_THRESHOLD_MS {
                self.last_suspend_offset = offset;
                true
            } else {
                false
            };

        let now_mono = mono_ms.saturating_sub(self.mono_origin);
        let late = next_wakes
            .iter()
            .any(|&wake| now_mono > wake.saturating_add(LIVENESS_CAP_MS));
        self.stalled_ms = if late {
            self.stalled_ms.saturating_add(WATCHDOG_INTERVAL_MS)
        } else {
            0
        };

        WatchdogStep {
            resumed_from_suspend,
            stalled: self.stalled_ms >= LIVENESS_CAP_MS,
        }
    }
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

struct Pn7150 {
    devs: [Option<ReaderDev>; 2],
    param_writes_used: [u32; 2],
}

impl Pn7150 {
    fn new() -> Pn7150 {
        Pn7150 {
            devs: [None, None],
            param_writes_used: [0, 0],
        }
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
            let mut reader = ReaderDev::open(path).map_err(map_err)?;
            reader.set_lpcd(false);
            let remaining = scootie_pn7150::hal::DEFAULT_PARAM_WRITE_TRIES
                .saturating_sub(self.param_writes_used[dev]);
            reader.set_param_write_tries(remaining);
            self.devs[dev] = Some(reader);
        }
        self.slot(dev)?.initialize().map_err(map_err)
    }

    fn deinitialize(&mut self, dev: usize) -> Result<(), NfcError> {
        if let Some(mut reader) = self.devs.get_mut(dev).and_then(Option::take) {
            self.param_writes_used[dev] =
                self.param_writes_used[dev].saturating_add(reader.param_writes_used());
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

fn parse_bool_flag(parser: &mut scootie_bus::args::Parser<'_>, flag: &str) -> bool {
    match parser.take_bool(flag) {
        Ok(v) => v,
        Err(scootie_bus::args::ArgError::InvalidValue { value, .. }) => {
            let name = flag.trim_start_matches('-');
            usage_error(&format!("invalid boolean value {value:?} for -{name}"));
        }
        Err(e) => usage_error(&e.to_string()),
    }
}

fn parse_args(argv: &[String]) -> Command {
    let mut socket = scootie_bus::DEFAULT_SOCKET.to_string();
    let mut debug = false;
    let mut battery1_active = false;
    let mut disable_battery1 = false;
    let mut parser = scootie_bus::args::Parser::from_argv(argv).allow_single_dash(true);
    loop {
        match parser.next_arg() {
            Ok(None) => break,
            Err(scootie_bus::args::ArgError::Help) => return Command::Help,
            Err(scootie_bus::args::ArgError::InvalidValue { flag, value, .. }) => {
                let name = flag.trim_start_matches('-');
                usage_error(&format!("invalid boolean value {value:?} for -{name}"));
            }
            Err(scootie_bus::args::ArgError::MissingValue(flag)) => {
                let name = flag.trim_start_matches('-');
                usage_error(&format!("flag needs an argument: -{name}"));
            }
            Err(scootie_bus::args::ArgError::UnknownFlag(flag)) => {
                let name = flag.trim_start_matches('-');
                usage_error(&format!("flag provided but not defined: -{name}"));
            }
            Err(e) => usage_error(&e.to_string()),
            Ok(Some(scootie_bus::args::Arg::Positional(p))) => {
                // Positional argument names the bus socket.
                socket = p.to_string();
            }
            Ok(Some(scootie_bus::args::Arg::Flag(flag))) => match flag.as_ref() {
                "--socket" => match parser.take_value("--socket") {
                    Ok(v) => socket = v,
                    Err(_) => usage_error("flag needs an argument: -socket"),
                },
                "--version" => return Command::Version,
                "--debug" => debug = parse_bool_flag(&mut parser, "--debug"),
                "--battery1-active" => {
                    battery1_active = parse_bool_flag(&mut parser, "--battery1-active");
                }
                "--disable-battery1" => {
                    disable_battery1 = parse_bool_flag(&mut parser, "--disable-battery1");
                }
                other => {
                    let _ = parser.unknown_flag(other);
                    let name = other.trim_start_matches('-');
                    usage_error(&format!("flag provided but not defined: -{name}"));
                }
            },
        }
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
            .configure(reader.index, reader.role == Role::Active);
    }
    let stop = match StopHandle::new() {
        Ok(s) => s,
        Err(e) => {
            log::error!("failed to create shutdown handle: {e}");
            std::process::exit(1);
        }
    };
    let (sig_ok, _shutdown_guard) = install_shutdown_stop(&SHUTDOWN, &stop);
    if !sig_ok {
        log::warn!("could not install SIGTERM/SIGINT handlers");
    }
    let origin = boottime_ms();
    let mono_origin = monotonic_ms();
    // One subscription connection feeds both workers, avoiding periodic polling
    // on an idle scooter.
    let mirror = crate::mirror::BusMirror::start(&opts.socket, stop.clone());
    mirror.wait_connected(Duration::from_secs(2));
    {
        let wake_mirror = mirror.clone();
        admission
            .lock()
            .set_wake(Arc::new(move || wake_mirror.wake_waiters()));
    }
    let mut workers = Vec::new();
    let mut next_wake: Vec<Arc<AtomicU64>> = Vec::new();
    for mut reader in readers {
        let socket = opts.socket.clone();
        let admission = admission.clone();
        let mirror = mirror.clone();
        let index = reader.index;
        reader.use_boottime(origin);
        let wake = Arc::new(AtomicU64::new(monotonic_ms().saturating_sub(mono_origin)));
        next_wake.push(wake.clone());
        let worker = match std::thread::Builder::new()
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
                bus.set_reconnect_override(
                    StateKey::Battery0,
                    "power-confirmed-off",
                    Val::Bool(false),
                );
                bus.set_reconnect_override(
                    StateKey::Battery1,
                    "power-confirmed-off",
                    Val::Bool(false),
                );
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
                    service.advance_to(boottime_ms().saturating_sub(origin), &mut bus, &mut dev);
                    // A reconnect drops the published suspend interlock, so
                    // republish it before sleeping on the reader deadline.
                    service.refresh_power_state(&mut bus, &mut dev);
                    let now_boot = boottime_ms().saturating_sub(origin);
                    let cap = if service.needs_refresh(&bus) {
                        250
                    } else {
                        LIVENESS_CAP_MS
                    };
                    let sleep = sleep_budget(service.next_deadline(), now_boot, cap);
                    // Publish the wake deadline on CLOCK_MONOTONIC (matching
                    // Condvar::wait_until) so suspend duration does not trigger
                    // a false stall.
                    let now_mono = monotonic_ms().saturating_sub(mono_origin);
                    wake.store(now_mono.saturating_add(sleep), Ordering::Relaxed);
                    // Do not advance `seen` here: the top of the loop
                    // compares `mirror.generation() != seen` to apply any
                    // delta that woke us from `wait`.
                    let _ = mirror.wait(seen, Duration::from_millis(sleep));
                }
            }) {
            Ok(worker) => worker,
            Err(error) => {
                log::error!("battery {index}: failed to spawn reader worker: {error}");
                std::process::exit(1);
            }
        };
        workers.push(worker);
    }
    // Worker liveness watchdog: a worker that stops making passes is a dead
    // battery monitor even if its thread has not returned, so exit for the
    // supervisor to restart. A legitimately long sleep (e.g., an inactive slot
    // waiting out its 30 min off update) sets a far deadline and is not a stall.
    let mut watchdog = WatchdogState::new(origin, mono_origin);
    while !SHUTDOWN.load(Ordering::SeqCst) && !stop.is_stopped() {
        if workers.iter().any(|worker| worker.is_finished()) {
            log::error!("battery reader worker terminated unexpectedly");
            std::process::exit(1);
        }
        let wakes: Vec<u64> = next_wake
            .iter()
            .map(|wake| wake.load(Ordering::Relaxed))
            .collect();
        let step = watchdog.check(boottime_ms(), monotonic_ms(), &wakes);
        if step.resumed_from_suspend {
            log::info!("battery watchdog detected suspend resume; waking reader workers");
            mirror.wake_waiters();
        }
        if step.stalled {
            log::error!("battery reader workers stalled past their deadline");
            std::process::exit(1);
        }
        if stop.wait_timeout(Duration::from_millis(WATCHDOG_INTERVAL_MS)) {
            break;
        }
    }
    stop.stop();
    mirror.stop();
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
