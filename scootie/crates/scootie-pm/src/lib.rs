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

use crate::bus::live_bus_builder;
use crate::clock::{boot_elapsed_ms, system_wall_ms};
use crate::platform::Platform;
use scootie_bus::args::{parse_socket_only, prog_name, ParseOutcome};
use scootie_bus::{poll_wait, sleep_budget, StopHandle, WakePipe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Set from the handler; the run loop performs the shutdown.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Idle cap: maximum wait when no FSM/timer deadline is nearer; state,
/// inhibitor, and queue updates wake immediately via [`WakePipe`].
const IDLE_CAP_MS: u64 = 60_000;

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

/// The power-manager applet. `args[0]` is `scootie-pm` (the multicall binary
/// normalizes it); logging is already initialised by the caller.
pub fn applet_main(args: Vec<String>) -> i32 {
    let usage = format!("usage: {} [--socket PATH]", prog_name(&args, "scootie-pm"));
    let socket = match parse_socket_only(&args, "scootie-pm", Some("SCOOTIE_BUS_SOCKET"), &usage) {
        ParseOutcome::Parsed(path) => PathBuf::from(path),
        ParseOutcome::Help => {
            println!("{usage}");
            return 0;
        }
        ParseOutcome::Error(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    log::info!("starting power manager");
    // Declared before `bus` so the mirror stops before the wake pipe drops.
    let wake_pipe = match WakePipe::new() {
        Ok(p) => p,
        Err(e) => {
            log::error!("scootie-pm: failed to create wake pipe: {e}");
            std::process::exit(1);
        }
    };
    let stop = match StopHandle::new() {
        Ok(s) => s,
        Err(e) => {
            log::error!("scootie-pm: failed to create stop handle: {e}");
            std::process::exit(1);
        }
    };
    // s6 stops the service with SIGTERM. Without a handler the default action
    // kills the process while it may be holding the modem disabled, so the
    // queued `disable` outlives the process and nothing re-enables the uplink.
    let (sig_ok, _shutdown_guard) = scootie_bus::sys::install_shutdown_stop(&SHUTDOWN, &stop);
    if !sig_ok {
        log::error!("scootie-pm: could not install SIGTERM/SIGINT handlers");
    }
    let mut bus = loop {
        if SHUTDOWN.load(Ordering::SeqCst) {
            return 0;
        }
        match live_bus_builder()
            .wake(wake_pipe.wake_callback())
            .stop(stop.clone())
            .connect(&socket)
        {
            Ok(b) => break b,
            Err(_) => {
                if stop.wait_timeout(Duration::from_millis(500)) || SHUTDOWN.load(Ordering::SeqCst)
                {
                    return 0;
                }
            }
        }
    };
    // The real backend: the kernel suspend state and the s6-linux-init commands,
    // rooted at `/`.
    let mut dev = Platform::new(PathBuf::from("/"));
    let mut svc = Service::new(ServiceConfig::default());
    svc.set_clock_sources(crate::clock::ClockSources::production_with_wake(
        PathBuf::from("/"),
        wake_pipe.wake_callback(),
    ));
    sync_wall(&mut svc);
    if let Err(e) = svc.start(&mut bus, &mut dev) {
        log::error!("scootie-pm: start failed: {e}");
        bus.stop();
        std::process::exit(1);
    }
    let boot_clock = BoottimeClock::start();
    loop {
        if SHUTDOWN.load(Ordering::SeqCst) {
            svc.stop(&mut bus);
            bus.stop();
            log::info!("scootie-pm: stopped");
            return 0;
        }
        wake_pipe.drain();
        let now_ms = boot_clock.elapsed_ms();
        let wall_ms = system_wall_ms();
        if let Some(w) = wall_ms {
            svc.set_wall(w);
        }
        svc.pump(&mut bus, &mut dev);
        if let Some(w) = wall_ms {
            svc.advance_to_wall(now_ms, w, &mut bus, &mut dev);
        } else {
            svc.advance_to(now_ms, &mut bus, &mut dev);
        }
        if SHUTDOWN.load(Ordering::SeqCst) {
            continue;
        }
        let sleep = sleep_budget(svc.next_deadline(), boot_clock.elapsed_ms(), IDLE_CAP_MS);
        poll_wait(&[], wake_pipe.raw_fd(), stop.raw_fd(), sleep);
    }
}

#[cfg(test)]
#[path = "../tests/unit/bin/scootie-pm.rs"]
mod bin_tests;
