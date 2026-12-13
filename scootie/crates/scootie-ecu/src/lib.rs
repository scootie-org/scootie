//! `scootie-ecu` — Bosch/Votol motor controller CAN service.
//!
//! Reads the Bosch/Votol controller off `can0` (125 kbit/s, configured by
//! `scootie-netcfg`) and publishes decoded telemetry as `engine-ecu` state on
//! the typed bus, using an explicit virtual-clock-driven state machine, the
//! broker's `Fault.raise/clear` capability (`engine-ecu:fault` /
//! `events:faults`), and the `/data/settings.toml`-backed settings capability.
//!
//! ```text
//! let mut svc = Service::new(cfg, Box::new(FileStore::new(path)));
//! svc.start(&mut bus, &mut dev, 0);
//! svc.advance_to(&mut bus, &mut dev, now_ms);
//! svc.pump(&mut bus, &mut dev, now_ms);
//! ```
//!
//! # Shipped path
//!
//! [`backend::socketcan::SocketCanDevice`] is an `AF_CAN` `CAN_RAW` socket bound
//! to the configured interface. Receive and transmit are one non-blocking
//! syscall each over `struct can_frame`, and error/RTR frames are discarded
//! before they can reach the decoder. Link state and counters come from the
//! rtnetlink reader in [`backend::netlink`]: controller state, the six
//! `can_device_stats`, the BERR counters, and the `rtnl_link_stats64`
//! error/drop fields. [`backend::reconnect::ReconnectingCanDevice`] owns the
//! socket lifecycle — open and read failures are retried with exponential
//! 500 ms → ×2 → 10 s backoff, a reopen never fabricates liveness, and a
//! transport failure is attributed as one until a recognised frame arrives.
//! [`Service`] samples the link at 1 Hz and emits one per-ID frame summary per
//! 60 s period.
//!
//! # Watchdog and power gate
//!
//! [`CommLostWatcher`] runs on a 500 ms tick: a powered controller
//! silent past 6 s gets up to two bounded `0x4EF` status probes, and silence
//! past the 8 s power-on grace raises synthetic fault E20. Every transmit
//! passes the single gate in [`Ecu`], which follows the
//! `engine-power`/`main-power` rails read from `vehicle` on that same tick:
//! an observed-off rail forbids transmission regardless of traffic, and only
//! the pre-observation window falls back to a fresh (<2 s) recognised frame.
//!
//! # Verification
//!
//! Host tests cover decode, the gate, the watchdog, the netlink parser and the
//! reconnect schedule (`tests/unit.rs` plus the in-module parser/round-trip
//! cases). `tests/host_backend.rs` drives the real socket against a `vcan`
//! interface; it is `#[ignore]`d because that link must be created by the host
//! owner. Board-only items stay board-only: bit timing and termination at
//! 125 kbit/s, ACK and bus-off on a real controller, cold-start timing against
//! the 8 s grace, suspend/resume socket staleness, sub-tick power-rail pulses,
//! the counter source, and driver-level error/RTR filtering.

pub mod backend;
pub mod bus;
pub mod can;
pub mod decode;
pub mod faults;
pub mod kers;
pub mod odometer;
pub mod service;
pub mod watchdog;

pub use bus::Bus;
pub use can::{CanDevice, Frame, LinkCounters, LinkEvent, LinkLevel, LinkSample, LinkState};
pub use decode::{ConfigReport, Ecu, GearRatios, PowerState, SoftwareVersion};
pub use faults::{Diagnostics, Fault, FaultCfg};
pub use kers::{BatteryTracker, KersActions, KersController, KersReason, RegenState, TempState};
pub use odometer::{FileStore, OdometerError, Store};
pub use service::{Service, ServiceConfig};
pub use watchdog::{CommLostWatcher, WatchdogEvent};

// ---------------------------------------------------------------------------
// Applet entry point
// ---------------------------------------------------------------------------
//
// `scootie-ecu` — the shipped service entry point.
//
// Connects to the scootie broker, runs the ECU core on a real monotonic clock,
// and publishes `engine-ecu` on the bus. The controller bus is the `AF_CAN`
// raw socket in [`crate::backend::socketcan`], owned by the reconnect
// wrapper in [`crate::backend::reconnect`]: the interface and its bitrate
// are configured by `scootie-netcfg`, a missing interface is retried with
// exponential backoff, and a socket killed by suspend is rebuilt rather than
// being reported as a silent controller. Every transmit is gated on the
// `engine-power`/`main-power` rails, the comm-lost watchdog publishes E20, and
// the service prints the 1 Hz link transitions and the 60 s per-ID frame
// summary.
//
// Host tests cover the decode, gate, watchdog, netlink and reconnect logic;
// `tests/host_backend.rs` drives the real socket against `vcan0` and is
// `#[ignore]`d because that link is created by the host owner. Bus timing,
// ACK/bus-off, controller cold start and the suspend path stay board-only.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use scootie_bus::args::{prog_name, Arg, ArgError, Parser};
use scootie_bus::sys::POLL_WAKE;
use scootie_bus::{
    poll_wait, sleep_budget, DisconnectPolicy, MirroredClient, StopHandle, WakePipe,
};

use crate::backend::reconnect::{ReconnectingCanDevice, SocketCanTransport};
use crate::odometer::DEFAULT_ODOMETER_FILE;

/// The process-wide stop flag. `SIGTERM`/`SIGINT` only store it; the main loop
/// checks it on its next iteration.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Idle cap: the 500 ms power/watchdog tick and 1 s link sample bound the
/// quiet case, while incoming CAN frames and bus mirror updates wake `poll(2)`
/// immediately.
const IDLE_CAP_MS: u64 = 500;

/// Write the comm-lost lines the watchdog decided on: E20 raises warn, clears
/// are info, and a power-off clear is not a recovery.
fn log_watchdog_events(service: &mut Service) {
    for event in service.drain_watchdog_events() {
        match event {
            WatchdogEvent::Raised { cause } => {
                log::warn!("ECU communication lost: {cause}, publishing E20")
            }
            WatchdogEvent::ClearedPowerOff => {
                log::info!("E20 cleared (ECU power removed, not recovery)")
            }
            WatchdogEvent::Cleared { frame_age_ms } => log::info!(
                "E20 cleared (frame received after {:.1}s)",
                frame_age_ms as f64 / 1_000.0
            ),
            WatchdogEvent::Unavailable { cause } => {
                log::warn!("ECU communication unavailable: {cause}")
            }
            WatchdogEvent::Probe { attempt, frame_age_ms } => log::info!(
                "ECU silent for {:.1}s, requesting status (attempt {attempt}/2)",
                frame_age_ms as f64 / 1_000.0
            ),
            WatchdogEvent::RecoveryProbe => {
                log::info!("ECU traffic resumed, requesting recovery confirmation")
            }
            WatchdogEvent::SilentAtRest { frame_age_ms } => log::info!(
                "ECU silent at rest: powered, no frame for {:.1}s, speed 0; checking responsiveness",
                frame_age_ms as f64 / 1_000.0
            ),
            WatchdogEvent::SilentAtRestEnded => {
                log::info!("ECU no longer silent at rest")
            }
        }
    }
}

/// The ecu applet's parsed command line.
#[derive(Debug, PartialEq, Eq)]
struct EcuArgs {
    socket: String,
    can_device: String,
    odometer_file: String,
    gear_ratios: Vec<u8>,
}

/// Parse the applet argv from `args[1]`: each flag consumes its value, a bare
/// positional argument sets the socket path, and malformed/unknown flags fail
/// with [`ArgError`].
fn parse_args(args: &[String]) -> Result<EcuArgs, ArgError> {
    let mut parsed = EcuArgs {
        socket: scootie_bus::DEFAULT_SOCKET.to_string(),
        can_device: "can0".to_string(),
        odometer_file: DEFAULT_ODOMETER_FILE.to_string(),
        gear_ratios: Vec::new(),
    };
    let mut parser = Parser::from_argv(args);
    while let Some(arg) = parser.next_arg()? {
        match arg {
            Arg::Flag(flag) => match flag.as_ref() {
                "--socket" => parsed.socket = parser.take_value("--socket")?,
                "--can-device" => parsed.can_device = parser.take_value("--can-device")?,
                "--odometer-file" => parsed.odometer_file = parser.take_value("--odometer-file")?,
                "--gear-ratios" => {
                    let raw = parser.take_value("--gear-ratios")?;
                    parsed.gear_ratios = raw
                        .split(',')
                        .filter(|p| !p.trim().is_empty())
                        .filter_map(|p| p.trim().parse::<u8>().ok())
                        .take(3)
                        .collect();
                }
                other => return Err(parser.unknown_flag(other)),
            },
            Arg::Positional(other) => parsed.socket = other.to_string(),
        }
    }
    Ok(parsed)
}

/// Run the `ecu` applet. `args` is the full argv, `args[0]` being the applet
/// name; logging is already initialised by the caller.
pub fn applet_main(args: Vec<String>) -> i32 {
    let prog = prog_name(&args, "scootie-ecu");
    let usage = format!(
        "usage: {prog} [--socket PATH] [--can-device NAME] [--odometer-file PATH] \
         [--gear-ratios A,B,C]"
    );
    let EcuArgs {
        socket,
        can_device,
        odometer_file,
        gear_ratios,
    } = match parse_args(&args) {
        Ok(parsed) => parsed,
        Err(ArgError::Help) => {
            println!("{usage}");
            return 0;
        }
        Err(err) => {
            eprintln!("{prog}: {err}\n{usage}");
            return 2;
        }
    };

    let cfg = ServiceConfig {
        can_device,
        gear_ratios,
    };
    let mut service = Service::new(cfg, Box::new(FileStore::new(odometer_file)));
    let stop = match StopHandle::new() {
        Ok(s) => s,
        Err(e) => {
            log::error!("failed to create shutdown handle: {e}");
            std::process::exit(1);
        }
    };
    let wake = match WakePipe::new() {
        Ok(w) => w,
        Err(e) => {
            log::error!("failed to create wake pipe: {e}");
            std::process::exit(1);
        }
    };
    let mut bus = match MirroredClient::builder(crate::bus::mirror_spec())
        .disconnect_policy(DisconnectPolicy::FallbackToClient)
        .wake(wake.wake_callback())
        .stop(stop.clone())
        .connect(&socket)
    {
        Ok(c) => c,
        Err(e) => {
            log::error!("cannot connect to {socket}: {e}");
            std::process::exit(1);
        }
    };
    // The reconnect wrapper owns the socket lifecycle: the interface may not
    // exist yet while `scootie-netcfg` brings it up, and a suspend kills it, so
    // open failures are retried on the backoff schedule instead of exiting.
    let mut dev = ReconnectingCanDevice::new(SocketCanTransport::new(&service.cfg.can_device), {
        let start = Instant::now();
        move || start.elapsed().as_millis() as u64
    });

    service.use_realtime_motion_clock();
    let start = Instant::now();
    service.start(&mut bus, &mut dev, 0);
    log::info!("ECU service running");
    let (sig_ok, _shutdown_guard) = scootie_bus::sys::install_shutdown_stop(&SHUTDOWN, &stop);
    if !sig_ok {
        log::warn!("could not install SIGTERM/SIGINT handlers");
    }

    loop {
        if SHUTDOWN.load(Ordering::SeqCst) {
            log::info!("shutting down ECU service");
            service.stop(&mut bus, &mut dev);
            stop.stop();
            bus.stop();
            break;
        }
        let now = start.elapsed().as_millis() as u64;
        service.advance_to(&mut bus, &mut dev, now);
        service.pump(&mut bus, &mut dev, now);
        for log in dev.drain_logs() {
            match log.level {
                crate::LinkLevel::Warn => log::warn!("{}", log.line),
                crate::LinkLevel::Info => log::info!("{}", log.line),
            }
        }
        log_watchdog_events(&mut service);
        for ev in service.drain_link_events() {
            let from = ev
                .from
                .map(|s| s.name())
                .unwrap_or_else(|| "first sample".to_string());
            let counters = ev.counters.map(|c| c.to_text()).unwrap_or_default();
            let line = format!(
                "CAN link {}: {} -> {}, {}",
                service.cfg.can_device,
                from,
                ev.to.name(),
                counters
            );
            match ev.level {
                crate::LinkLevel::Warn => log::warn!("{line}"),
                crate::LinkLevel::Info => log::info!("{line}"),
            }
        }
        for line in service.drain_frame_summaries() {
            log::debug!("{line}");
        }
        let earliest = [service.next_deadline(), dev.retry_at_ms()]
            .into_iter()
            .flatten()
            .min();
        let wait_ms = sleep_budget(earliest, start.elapsed().as_millis() as u64, IDLE_CAP_MS);
        let ready = if let Some(can_fd) = dev.raw_fd() {
            poll_wait(&[can_fd], wake.raw_fd(), stop.raw_fd(), wait_ms)
        } else {
            poll_wait(&[], wake.raw_fd(), stop.raw_fd(), wait_ms)
        };
        if (ready & POLL_WAKE) != 0 {
            wake.drain();
        }
    }
    drop(bus);
    drop(wake);
    0
}

#[cfg(test)]
#[path = "../tests/unit/bin/scootie-ecu.rs"]
mod bin_tests;
