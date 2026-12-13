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
use scootie_bus::args::{prog_name, Arg, ArgError, Parser};
use scootie_bus::{poll_wait, sleep_budget, StopHandle, WakePipe};
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Idle cap for bus/input servicing. The sensor/heading/interrupt/apply timers
/// are real work and pull the sleep down to their own deadline; watched state
/// updates, hardware motion IRQs, and RPC invokes wake earlier via `poll(2)`.
const IDLE_CAP_MS: u64 = 60_000;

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

/// The motion applet. `args[0]` is `scootie-motion` (the multicall binary
/// normalizes it); logging is already initialised by the caller.
pub fn applet_main(args: Vec<String>) -> i32 {
    let mut socket = scootie_bus::DEFAULT_SOCKET.to_string();
    let mut streaming_enabled = false;
    let mut parser = Parser::from_argv(&args);
    loop {
        match parser.next_arg() {
            Ok(None) => break,
            Ok(Some(Arg::Flag(flag))) => match flag.as_ref() {
                "--socket" => {
                    if let Ok(v) = parser.take_value("--socket") {
                        socket = v;
                    }
                }
                "--stream-telemetry" => streaming_enabled = true,
                other => {
                    let _ = parser.unknown_flag(other);
                }
            },
            Ok(Some(Arg::Positional(pos))) => {
                socket = pos.to_string();
            }
            Err(ArgError::Help) => {
                println!(
                    "usage: {} [--socket PATH]",
                    prog_name(&args, "scootie-motion")
                );
                return 0;
            }
            Err(_) => {}
        }
    }
    log::info!("starting motion service");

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
        streaming_enabled,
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
        let wait_ms = sleep_budget(
            service.next_deadline(),
            start.elapsed().as_millis() as u64,
            IDLE_CAP_MS,
        );
        let mut extra = [0 as RawFd; 2];
        let mut n = 0;
        if let Some(fd) = bus.cmd_raw_fd() {
            extra[n] = fd;
            n += 1;
        }
        if service.interrupt_enabled() {
            if let Some(fd) = dev.irq_raw_fd() {
                extra[n] = fd;
                n += 1;
            }
        }
        let mask = poll_wait(&extra[..n], wake.raw_fd(), stop.raw_fd(), wait_ms);
        if (mask & scootie_bus::sys::POLL_WAKE) != 0 {
            wake.drain();
        }
    }
    drop(bus);
    drop(wake);
    0
}

#[cfg(test)]
#[path = "../tests/unit/bin/scootie-motion.rs"]
mod bin_tests;
