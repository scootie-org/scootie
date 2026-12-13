//! `scootie-vehicle` — the vehicle hub service.
//!
//! Owns the vehicle state machine, the GPIO/LED actions behind it, and the
//! `usb0` recovery gate. Runs as an explicit virtual-clock-driven state machine
//! publishing typed bus state (`vehicle`), consuming command queues
//! (`scooter:*`), emitting topics (`buttons`), and reading the
//! `/data/settings.toml`-backed settings capability.
//!
//! Two seams matter to the rest of the system:
//!
//! * the **settings state-ready barrier**: [`Service::start`] refuses to
//!   begin until the broker reports the settings capability seeded, so no
//!   consumer — this one included — can observe an unseeded settings state;
//! * **dashboard power**: the service publishes `system.dashboard-power = on|off`,
//!   which the PPP link manager follows (`system.ppp-link`).
//!
//! ## State keys
//!
//! Callers pass the shipped `scootie-bus` client directly: `vehicle` (the
//! service's own hash), `system` (`usb0-gate`, `dashboard-power`,
//! keycard pairing counts), `settings`, `dashboard` (`ready`, `menu-open`),
//! `keycard` (`authentication`), `power-manager` (`hibernate-request-id`), and
//! `ble` (`status`).
//!
//! ```text
//! let mut svc = Service::new(ServiceConfig::default());
//! svc.start(&mut bus, &mut dev)?;
//! svc.input("kickstand", true, &mut bus, &mut dev);
//! svc.pump(&mut bus, &mut dev);
//! svc.advance_realtime(&mut bus, &mut dev);
//! ```

pub mod bus;
pub mod consts;
pub mod device;
pub mod fsm;
pub mod hw;
pub mod led_curves;
pub mod nav;
pub mod service;
pub mod trip;

pub use bus::{Bus, LiveBus};
pub use consts::VehicleState;
pub use device::{HwError, VehicleHardware};
pub use service::{Service, ServiceConfig, Usb0Gate};

// ---------------------------------------------------------------------------
// Applet entry point
//
// Connects to the scootie broker, runs the vehicle core on a real monotonic
// clock, and drives the GPIO/PWM/input/usb0 backend ([`hw::BoardHardware`]). On
// a host with no board, every hardware operation reports `LineFailed` and drive
// stays inhibited while unavailable devices are retried.

use crate::hw::BoardHardware;
use scootie_bus::args::{self, Arg, ArgError};
use scootie_bus::sleep_budget;
use std::io::Write;
use std::os::fd::FromRawFd;
use std::sync::atomic::{AtomicBool, Ordering};

/// The process-wide stop flag. `SIGTERM`/`SIGINT` only store it; the loop
/// notices at its next iteration and `Service::stop` runs in normal context.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Idle cap. State, sets, and command queues are push-driven via
/// [`scootie_bus::MirroredClient`] + `WakePipe`, and evdev/SIGTERM wake
/// `poll(2)` immediately, so an idle service sleeps up to 60 s.
const IDLE_CAP_MS: u64 = 60_000;

/// s6 supplies fd 3 only when the service is launched with --notify-ready.
/// Verify it is a pipe so a manual invocation cannot write into a broker socket
/// that happened to acquire that descriptor. Closing it completes the handshake.
fn notify_ready() -> std::io::Result<()> {
    // SAFETY: fstat writes to initialized storage and does not take fd ownership.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(3, &mut stat) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if stat.st_mode & libc::S_IFMT != libc::S_IFIFO {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "s6 readiness fd 3 is not a pipe",
        ));
    }
    // SAFETY: the explicit supervisor flag transfers its dedicated pipe to us.
    let mut pipe = unsafe { std::fs::File::from_raw_fd(3) };
    pipe.write_all(b"\n")
}

#[derive(Debug, PartialEq, Eq)]
struct VehicleArgs {
    socket: String,
    readiness_requested: bool,
    boot_led: Option<String>,
}

fn parse_args(args: &[String]) -> Result<VehicleArgs, ArgError> {
    let mut parsed = VehicleArgs {
        socket: scootie_bus::DEFAULT_SOCKET.to_string(),
        readiness_requested: false,
        boot_led: None,
    };
    let mut parser = args::Parser::from_argv(args);
    while let Some(arg) = parser.next_arg()? {
        match arg {
            Arg::Flag(flag) => match flag.as_ref() {
                "--socket" => parsed.socket = parser.take_value("--socket")?,
                "--notify-ready" => {
                    parsed.readiness_requested = parser.take_bool("--notify-ready")?
                }
                "--boot-led" => parsed.boot_led = Some(parser.take_value("--boot-led")?),
                other => return Err(parser.unknown_flag(other)),
            },
            Arg::Positional(other) => {
                return Err(ArgError::UnexpectedPositional(other.to_string()));
            }
        }
    }
    Ok(parsed)
}

/// The vehicle applet. `args[0]` is `scootie-vehicle` (the multicall binary
/// normalizes it); logging is already initialised by the caller via
/// `scootie_log::init_cli`, which consumes `--log-level` before dispatch.
pub fn applet_main(args: Vec<String>) -> i32 {
    let prog = args::prog_name(&args, "scootie-vehicle");
    let usage = format!("usage: {prog} [--socket PATH] [--notify-ready] [--boot-led COLOR]");
    let VehicleArgs {
        socket,
        readiness_requested,
        boot_led,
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

    if let Some(color) = boot_led {
        let brightness = if color == "off" { 0 } else { 255 };
        return match hw::dbc_led::DbcLed::open(hw::dbc_led::DBC_LED_I2C_DEVICE)
            .and_then(|mut led| led.set(&color, brightness))
        {
            Ok(()) => 0,
            Err(_) => 1,
        };
    }

    // The folded trip counter is durable on target; the config default is the
    // in-memory store for host tests and scenarios.
    let cfg = ServiceConfig {
        trip_counter_socket: Some(std::path::PathBuf::from(&socket)),
        ..ServiceConfig::default()
    };
    let stop = match scootie_bus::StopHandle::new() {
        Ok(s) => s,
        Err(e) => {
            log::error!("cannot create stop handle: {e}");
            std::process::exit(1);
        }
    };
    let mut service = Service::new(cfg);
    service.load_led_curves();
    let mut bus = match LiveBus::connect_with_stop(std::path::Path::new(&socket), stop.clone()) {
        Ok(c) => c,
        Err(e) => {
            log::error!("cannot connect to {socket}: {e}");
            std::process::exit(1);
        }
    };
    let mut dev = BoardHardware::open();
    service.use_realtime_clock();

    if let Err(e) = service.start(&mut bus, &mut dev) {
        log::error!("start refused: {e}");
        std::process::exit(1);
    }
    log::info!("connected to {socket}; running");
    let (sig_ok, _shutdown_guard) = scootie_bus::sys::install_shutdown_stop(&SHUTDOWN, &stop);
    if !sig_ok {
        log::warn!("could not install SIGTERM/SIGINT handlers; stopping only on a fatal error");
    }
    if readiness_requested {
        if let Err(error) = notify_ready() {
            log::error!("cannot notify supervisor of vehicle readiness: {error}");
            std::process::exit(1);
        }
    }

    loop {
        if SHUTDOWN.load(Ordering::SeqCst) || stop.is_stopped() {
            log::info!("shutting down vehicle service");
            service.stop(&mut bus, &mut dev);
            bus.stop();
            break;
        }
        bus.drain_wake();
        service.refresh_clock();
        let now = service.now();
        dev.recover(now, service.hardware_setup_allowed());
        service.refresh_clock();
        let now = service.now();
        // Deliver physical input edges before bus work so button events
        // (`TOPIC_BUTTONS`) are never delayed by command queue drains.
        for (line, value) in dev.poll_inputs(now) {
            service.input(line, value, &mut bus, &mut dev);
        }
        service.advance_realtime(&mut bus, &mut dev);
        service.pump(&mut bus, &mut dev);
        // Coils/timers are checked again after bus work, before sleeping.
        service.advance_realtime(&mut bus, &mut dev);
        let next = [service.next_deadline(), dev.next_deadline()]
            .into_iter()
            .flatten()
            .min();
        let sleep = sleep_budget(next, crate::service::monotonic_ms(), IDLE_CAP_MS);
        dev.wait_with_fds(sleep, bus.wake_fd(), Some(stop.raw_fd()), bus.cmd_raw_fd());
    }
    0
}

#[cfg(test)]
#[path = "../tests/unit/bin/scootie-vehicle.rs"]
mod bin_tests;
