//! `scootie-motion` — BMX055 IMU and motion detection service.
//!
//! The sole owner of the BMX055 9-axis IMU on the MDB. It exposes raw sensor
//! telemetry, tilt-compensated magnetic heading and motion-engine events, and
//! it derives the chip configuration reactively from `alarm.status` +
//! `power-manager.state` so no consumer writes registers itself. Driven by an
//! explicit, virtual-clock-driven state machine, publishing typed bus state
//! (`motion`) and topics (`motion:interrupt`, `motion:sensors`,
//! `motion:heading`).
//!
//! ```text
//! let mut svc = Service::new(ServiceConfig::default());
//! svc.start(&mut bus, &mut dev);
//! svc.pump(&mut bus, &mut dev);
//! svc.advance_to(now_ms, &mut bus, &mut dev);
//! svc.serve_rpc_once(&mut bus, &mut dev);
//! ```

pub mod bmx055;
pub mod bus;
pub mod config;
pub mod consts;
pub mod controller;
pub mod device;
pub mod heading;
pub mod i2c;
pub mod profile;
pub mod rpc;
pub mod service;

pub use config::ServiceConfig;
pub use controller::Controller;
pub use device::{Imu, ImuError};
pub use heading::{Calibration, HeadingFilter};
pub use profile::{Profile, Spec};
pub use service::{RpcHandled, Service};

// ---------------------------------------------------------------------------
// Applet entry point
//
// Connects to the scootie broker, runs the motion core on a real monotonic
// clock, and publishes `motion` state plus the `motion:interrupt`,
// `motion:sensors` and `motion:heading` topics. The BMX055 is the real
// [`bmx055::Bmx055`] backend over `/dev/i2c-3`; its gpio-keys evdev line
// is the fast interrupt path, with the service's `INT_STATUS_0` poller as
// the watchdog.
//
// The `motion.prepare-hibernation` RPC is registered directly on the main
// `MirroredClient` command connection: the main loop waits in `poll(2)` on
// `[wake_fd, stop_fd, bus.cmd_raw_fd()]` bounded by `service.next_deadline()`,
// drains queued invokes with `try_next_invoke()`, and replies on the same
// connection so broker handler ownership (`p.handler == conn`) always holds.

use crate::bmx055::{Bmx055, EVDEV_DEVICE};
use crate::bus::live_bus_builder;
use scootie_bus::{StopHandle, WakePipe};
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Idle cap for bus/input servicing. The sensor/heading/interrupt/apply timers
/// are real work and pull the sleep down to their own deadline; watched state
/// updates and RPC invokes wake earlier via `poll(2)`.
const IDLE_CAP_MS: u64 = 500;

/// Sleep before the next pass: to the earliest armed deadline, capped.
fn sleep_budget(next_deadline: Option<u64>, now_ms: u64) -> u64 {
    next_deadline
        .map(|due| due.saturating_sub(now_ms).clamp(1, IDLE_CAP_MS))
        .unwrap_or(IDLE_CAP_MS)
}

/// Unix epoch milliseconds (`CLOCK_REALTIME`) for durable cross-service wake
/// timestamps (`motion:wake-cause`), matching `scootie-alarm::consume_wake_cause`.
fn system_wall_ms() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
}

fn sync_wall(svc: &mut Service) {
    if let Some(ms) = system_wall_ms() {
        svc.set_wall_ms(ms);
    }
}

/// Wait for an incoming RPC invoke on `cmd_fd`, a mirrored state update on
/// `wake`, a shutdown signal on `stop_fd`, or `timeout_ms`.
fn poll_wait(cmd_fd: Option<RawFd>, wake: &WakePipe, stop_fd: RawFd, timeout_ms: u64) {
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
            fd: cmd_fd.unwrap_or(-1),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let nfds = if cmd_fd.is_some() { 3 } else { 2 };
    let timeout = timeout_ms.min(i32::MAX as u64) as libc::c_int;
    // SAFETY: `fds[..nfds]` is a valid array of `pollfd` structs.
    let rc = unsafe { libc::poll(fds.as_mut_ptr(), nfds, timeout) };
    if rc > 0 && (fds[0].revents & libc::POLLIN) != 0 {
        wake.drain();
    }
}

/// The applet name from `args[0]`, for usage lines (`cargo run` passes a path).
fn prog_name(args: &[String]) -> &str {
    args.first()
        .and_then(|a| a.rsplit('/').next())
        .unwrap_or("scootie-motion")
}

/// The motion applet. `args[0]` is `scootie-motion` (the multicall binary
/// normalizes it); logging is already initialised by the caller.
pub fn applet_main(args: Vec<String>) -> i32 {
    if matches!(args.get(1).map(String::as_str), Some("-h" | "--help")) {
        println!("usage: {} [--socket PATH]", prog_name(&args));
        return 0;
    }
    log::info!("starting motion service");
    let mut socket = scootie_bus::DEFAULT_SOCKET.to_string();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" if i + 1 < args.len() => {
                socket = args[i + 1].clone();
                i += 1;
            }
            other => {
                if !other.starts_with('-') {
                    socket = other.to_string();
                }
            }
        }
        i += 1;
    }

    let stop = match StopHandle::new() {
        Ok(s) => s,
        Err(e) => {
            log::error!("scootie-motion: failed to create shutdown handle: {e}");
            std::process::exit(1);
        }
    };
    let wake = match WakePipe::new() {
        Ok(w) => w,
        Err(e) => {
            log::error!("scootie-motion: failed to create wake pipe: {e}");
            std::process::exit(1);
        }
    };

    // Configure the default gpio-keys node; the service only calls
    // `int_edge_pending` when configured. A missing node is not an error — the
    // backend reports no edge and the I2C poller covers it.
    let cfg = ServiceConfig {
        evdev_device: Some(EVDEV_DEVICE.to_string()),
        ..ServiceConfig::default()
    };
    let mut service = Service::new(cfg);
    let mut bus = match live_bus_builder()
        .wake(wake.wake_callback())
        .stop(stop.clone())
        .connect(&socket)
    {
        Ok(b) => b,
        Err(e) => {
            log::error!("scootie-motion: cannot connect to {socket}: {e}");
            std::process::exit(1);
        }
    };
    let mut dev = Bmx055::new();

    let start = Instant::now();
    sync_wall(&mut service);
    service.start(&mut bus, &mut dev);
    let (sig_ok, _shutdown_guard) = scootie_bus::sys::install_shutdown_stop(&SHUTDOWN, &stop);
    if !sig_ok {
        log::error!("scootie-motion: could not install SIGTERM/SIGINT handlers");
    }

    loop {
        if SHUTDOWN.load(Ordering::SeqCst) {
            stop.stop();
            bus.stop();
            break;
        }
        let now = start.elapsed().as_millis() as u64;
        service.drain_rpcs(&mut bus, &mut dev);
        service.advance_to(now, &mut bus, &mut dev);
        sync_wall(&mut service);
        service.pump(&mut bus, &mut dev);
        service.drain_rpcs(&mut bus, &mut dev);
        let wait_ms = sleep_budget(service.next_deadline(), start.elapsed().as_millis() as u64);
        poll_wait(bus.cmd_raw_fd(), &wake, stop.raw_fd(), wait_ms);
    }
    drop(bus);
    drop(wake);
    0
}

#[cfg(test)]
#[path = "../tests/unit/bin/scootie-motion.rs"]
mod bin_tests;
