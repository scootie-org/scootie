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
//! silent past 3 s gets up to two bounded `0x4EF` status probes, and silence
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
pub use odometer::{FileStore, Store};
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

use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use scootie_bus::{DisconnectPolicy, MirroredClient, StopHandle, WakePipe};

use crate::backend::reconnect::{ReconnectingCanDevice, SocketCanTransport};
use crate::odometer::DEFAULT_ODOMETER_FILE;

/// The process-wide stop flag. `SIGTERM`/`SIGINT` only store it; the main loop
/// checks it on its next iteration.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Idle cap: the 500 ms power/watchdog tick and 1 s link sample bound the
/// quiet case, while incoming CAN frames and bus mirror updates wake `poll(2)`
/// immediately.
const IDLE_CAP_MS: u64 = 500;

/// Compute the `poll(2)` timeout until the earliest armed timer or CAN socket
/// reconnect retry, capped at `IDLE_CAP_MS`.
fn poll_timeout_ms(next_deadline: Option<u64>, retry_at: Option<u64>, now_ms: u64) -> u64 {
    [next_deadline, retry_at]
        .into_iter()
        .flatten()
        .min()
        .map(|due| due.saturating_sub(now_ms).clamp(1, IDLE_CAP_MS))
        .unwrap_or(IDLE_CAP_MS)
}

/// Wait for an incoming CAN frame, a mirrored bus update, a shutdown signal, or
/// the next service deadline without busy-polling.
fn poll_wait(can_fd: Option<RawFd>, wake: &WakePipe, stop_fd: RawFd, timeout_ms: u64) {
    let mut fds = [
        libc::pollfd {
            fd: wake.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: stop_fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: can_fd.unwrap_or(-1),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let nfds = if can_fd.is_some() { 3 } else { 2 };
    let timeout = timeout_ms.min(i32::MAX as u64) as libc::c_int;
    // SAFETY: `fds[..nfds]` is a valid array of `pollfd` structs.
    let rc = unsafe { libc::poll(fds.as_mut_ptr(), nfds, timeout) };
    if rc > 0 && (fds[0].revents & libc::POLLIN) != 0 {
        wake.drain();
    }
}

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
struct EcuArgs {
    socket: String,
    can_device: String,
    odometer_file: String,
    gear_ratios: Vec<u8>,
}

/// Parse the applet argv from `args[1]`: each flag consumes its value, an
/// unknown flag is ignored and a bare (non-flag) argument is the socket.
fn parse_args(args: &[String]) -> EcuArgs {
    let mut parsed = EcuArgs {
        socket: scootie_bus::DEFAULT_SOCKET.to_string(),
        can_device: "can0".to_string(),
        odometer_file: DEFAULT_ODOMETER_FILE.to_string(),
        gear_ratios: Vec::new(),
    };
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" => {
                if let Some(path) = scootie_bus::socket_arg(&args[i..]) {
                    parsed.socket = path.to_string();
                    i += 1;
                }
            }
            "--can-device" if i + 1 < args.len() => {
                parsed.can_device = args[i + 1].clone();
                i += 1;
            }
            "--odometer-file" if i + 1 < args.len() => {
                parsed.odometer_file = args[i + 1].clone();
                i += 1;
            }
            "--gear-ratios" if i + 1 < args.len() => {
                parsed.gear_ratios = args[i + 1]
                    .split(',')
                    .filter(|p| !p.trim().is_empty())
                    .filter_map(|p| p.trim().parse::<u8>().ok())
                    .take(3)
                    .collect();
                i += 1;
            }
            other if !other.starts_with('-') => parsed.socket = other.to_string(),
            _ => {}
        }
        i += 1;
    }
    parsed
}

/// Run the `ecu` applet. `args` is the full argv, `args[0]` being the applet
/// name; logging is already initialised by the caller.
pub fn applet_main(args: Vec<String>) -> i32 {
    if matches!(args.get(1).map(String::as_str), Some("-h" | "--help")) {
        println!(
            "usage: {} [--socket PATH] [--can-device NAME] [--odometer-file PATH] \
             [--gear-ratios A,B,C]",
            args[0]
        );
        return 0;
    }
    let EcuArgs {
        socket,
        can_device,
        odometer_file,
        gear_ratios,
    } = parse_args(&args);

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

    bus.client_mut().set_io_timeout(Duration::from_millis(10));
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
        let wait_ms = poll_timeout_ms(
            service.next_deadline(),
            dev.retry_at_ms(),
            start.elapsed().as_millis() as u64,
        );
        poll_wait(dev.raw_fd(), &wake, stop.raw_fd(), wait_ms);
    }
    drop(bus);
    drop(wake);
    0
}

#[cfg(test)]
#[path = "../tests/unit/bin/scootie-ecu.rs"]
mod bin_tests;
