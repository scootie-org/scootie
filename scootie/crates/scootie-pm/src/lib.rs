//! `scootie-pm` — power management service.
//!
//! Coordinates suspend, hibernation, reboot, last-ditch battery protection,
//! scheduled cron hibernation, CPU governor control, and the `power:inhibits`
//! set protocol (where the modem holds `scootie-modem`) as an explicit
//! clock-driven state machine backed by the scootie bus.
//!
//! ```text
//! let mut svc = Service::new(ServiceConfig::default());
//! svc.start(&mut bus, &mut dev)?;
//! svc.pump(&mut bus, &mut dev);
//! svc.advance_to(now_ms, &mut bus, &mut dev);
//! ```

pub mod bus;
pub mod clock;
pub mod cron;
pub mod device;
pub mod fsm;
pub mod hibernation;
pub mod inhibitor;
pub mod platform;
pub mod service;

pub use clock::ClockSources;
pub use service::{Service, ServiceConfig};

/// Serializes temp-script write + exec across parallel unit test threads so
/// one thread's `fork()` cannot briefly inherit another thread's writable
/// script FD and trigger `ETXTBSY` (`os error 26`) on Linux.
#[cfg(test)]
pub(crate) static TEST_SCRIPT_EXEC_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

// ---------------------------------------------------------------------------
// Applet entry point
//
// Connects to the scootie broker and runs the power manager on a real monotonic
// clock. The platform side (kernel suspend through `/sys/power/state`, the
// s6-linux-init `/sbin/poweroff`/`/sbin/reboot`, the cpufreq governor, the tty
// wakeup lines and the `/data` scheduled-hibernate marker) is
// [`platform::Platform`]. A failed power call is logged and the FSM returns to
// `running` instead of pretending the scooter powered off.

use crate::clock::{boot_elapsed_ms, system_wall_ms};
use crate::platform::Platform;
use scootie_bus::client::Client;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Set from the handler; the run loop performs the shutdown.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Idle cap: bus settings/inhibitor snapshots are polled at this cadence when
/// no FSM/timer deadline is nearer (the old loop used 100 ms always).
const IDLE_CAP_MS: u64 = 500;

/// Sleep before the next pass: to the earliest armed deadline, capped.
fn sleep_budget(next_deadline: Option<u64>, now_ms: u64) -> u64 {
    next_deadline
        .map(|due| due.saturating_sub(now_ms).clamp(1, IDLE_CAP_MS))
        .unwrap_or(IDLE_CAP_MS)
}

/// Suspend-inclusive monotonic clock (`CLOCK_BOOTTIME`) for driving `Service`
/// so time spent in RAM suspend advances `pm.hibernation-timer` and deadlines.
struct BoottimeClock {
    origin_boot_ms: Option<u64>,
    fallback: std::time::Instant,
}

impl BoottimeClock {
    fn start() -> Self {
        Self {
            origin_boot_ms: boot_elapsed_ms(),
            fallback: std::time::Instant::now(),
        }
    }

    fn elapsed_ms(&self) -> u64 {
        match (self.origin_boot_ms, boot_elapsed_ms()) {
            (Some(origin), Some(now)) => now.saturating_sub(origin),
            _ => self.fallback.elapsed().as_millis() as u64,
        }
    }
}

extern "C" fn on_signal(_sig: libc::c_int) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

/// `--socket <path>` (the run script's argument), else `$SCOOTIE_BUS_SOCKET`, else
/// the image default.
fn socket_path(argv: Vec<String>) -> std::path::PathBuf {
    let mut args = argv.into_iter().skip(1);
    while let Some(a) = args.next() {
        if a == "--socket" {
            if let Some(p) = args.next() {
                return std::path::PathBuf::from(p);
            }
        }
    }
    std::env::var("SCOOTIE_BUS_SOCKET")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("/run/scootie/bus.sock"))
}

/// Seed or resync the service wall clock from `CLOCK_REALTIME`.
///
/// `Service::new` starts at wall 0 and `advance_to` only adds the monotonic
/// delta, so an unseeded service compares uptime against
/// `/etc/build-timestamp` forever: the plausibility floor never passes,
/// `time_synced`/`clock_valid` never open and scheduled hibernation never
/// fires. A pre-epoch reading leaves the wall untouched.
///
/// Resyncing every tick makes `wall_ms` track `CLOCK_REALTIME` rather than
/// drifting from the monotonic delta alone. A suspend that froze the RTC then
/// shows up as wall lagging `CLOCK_BOOTTIME`, which is exactly what the
/// boottime guard suppresses; the guard is marked once on acceptance and not
/// re-marked after resume.
fn sync_wall(svc: &mut Service) {
    if let Some(ms) = system_wall_ms() {
        svc.set_wall(ms);
    }
}

/// The applet name from `args[0]`, for usage lines (`cargo run` passes a path).
fn prog_name(args: &[String]) -> &str {
    args.first()
        .and_then(|a| a.rsplit('/').next())
        .unwrap_or("scootie-pm")
}

/// The power-manager applet. `args[0]` is `scootie-pm` (the multicall binary
/// normalizes it); logging is already initialised by the caller.
pub fn applet_main(args: Vec<String>) -> i32 {
    if matches!(args.get(1).map(String::as_str), Some("-h" | "--help")) {
        println!("usage: {} [--socket PATH]", prog_name(&args));
        return 0;
    }
    log::info!("starting power manager");
    let socket = socket_path(args);
    let mut bus = loop {
        match Client::connect(&socket) {
            Ok(c) => break c,
            Err(_) => std::thread::sleep(Duration::from_millis(500)),
        }
    };
    // The real backend: the kernel suspend state and the s6-linux-init commands,
    // rooted at `/`.
    let mut dev = Platform::new(PathBuf::from("/"));
    let mut svc = Service::new(ServiceConfig::default());
    sync_wall(&mut svc);
    if let Err(e) = svc.start(&mut bus, &mut dev) {
        log::error!("scootie-pm: start failed: {e}");
        std::process::exit(1);
    }
    // s6 stops the service with SIGTERM. Without a handler the default action
    // kills the process while it may be holding the modem disabled, so the
    // queued `disable` outlives the process and nothing re-enables the uplink.
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }
    let boot_clock = BoottimeClock::start();
    loop {
        if SHUTDOWN.load(Ordering::SeqCst) {
            svc.stop(&mut bus);
            log::info!("scootie-pm: stopped");
            return 0;
        }
        let now_ms = boot_clock.elapsed_ms();
        svc.pump(&mut bus, &mut dev);
        if let Some(wall_ms) = system_wall_ms() {
            svc.advance_to_wall(now_ms, wall_ms, &mut bus, &mut dev);
        } else {
            svc.advance_to(now_ms, &mut bus, &mut dev);
        }
        let sleep = sleep_budget(svc.next_deadline(), boot_clock.elapsed_ms());
        std::thread::sleep(Duration::from_millis(sleep));
    }
}

#[cfg(test)]
#[path = "../tests/unit/bin/scootie-pm.rs"]
mod bin_tests;
