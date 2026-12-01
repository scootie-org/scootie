//! `scootie-alarm` — vehicle alarm controller.
//!
//! Arms and escalates the vehicle alarm, drives the horn and hazard cues through
//! the **vehicle command queues** (`scooter:horn`, `scooter:blinker`) and the
//! re-hibernation request (`scooter:power`), holds the power-manager suspend
//! inhibitor while the alarm must not sleep, and gates suspend on motion's
//! `prepare-hibernation` RPC. Runs as an explicit, virtual-clock-driven state
//! machine over bus state (`alarm`, `vehicle`, `settings`, `power-manager`,
//! `motion`), topics (`motion:interrupt`, `vehicle`), command queues
//! (`scooter:*`) and the `power:inhibits` set.
//!
//! ```text
//! let mut svc = Service::new(ServiceConfig::default());
//! svc.start(&mut bus, 0, 0)?;
//! svc.subscribe(&mut bus)?;
//! svc.pump(&mut bus);
//! svc.advance_to(now_ms, &mut bus);
//! ```

pub mod bus;
pub mod fsm;
pub mod service;

pub use fsm::{Event, Flags, State, Timer, VehicleState};
pub use service::{is_hibernating_imminent, Service, ServiceConfig};

// ---------------------------------------------------------------------------
// Applet entry point
// ---------------------------------------------------------------------------
//
// `scootie-alarm` — the shipped service entry point.
//
// Connects to the scootie broker and runs the alarm core on the real monotonic
// clock. The bus is a blocking socket, so topic subscriptions are read by a
// small **reader thread** with its own connection; everything else — the
// watched-hash diff, the command queue and every timer — runs in the main loop,
// so the horn pattern keeps its cadence while no bus message is in flight.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The process-wide stop flag. `SIGTERM`/`SIGINT` only store it; the loop
/// notices at its next pass and runs `Service::stop` in normal context.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Async-signal-safe: one `SeqCst` atomic store, nothing else.
extern "C" fn on_signal(_sig: libc::c_int) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

/// Install the SIGTERM/SIGINT handlers; `false` if the kernel refused.
fn install_signal_handlers() -> bool {
    // SAFETY: the handler only stores an atomic, which is async-signal-safe.
    unsafe {
        let handler = on_signal as *const () as libc::sighandler_t;
        libc::signal(libc::SIGTERM, handler) != libc::SIG_ERR
            && libc::signal(libc::SIGINT, handler) != libc::SIG_ERR
    }
}

/// Idle cap: the reader thread's messages and the watched-hash diff are polled
/// at this cadence when no timer is nearer.
const IDLE_CAP_MS: u64 = 500;

/// Sleep before the next pass: to the earliest armed deadline, capped.
fn sleep_budget(next_deadline: Option<u64>, now_ms: u64) -> u64 {
    next_deadline
        .map(|due| due.saturating_sub(now_ms).clamp(1, IDLE_CAP_MS))
        .unwrap_or(IDLE_CAP_MS)
}

/// The socket the applet is told to use: a `--socket PATH` pair or a bare
/// (non-flag) argument, last one winning. `args[0]` is the applet name.
fn parse_socket(args: &[String]) -> String {
    let mut socket = scootie_bus::DEFAULT_SOCKET.to_string();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" => {
                if let Some(path) = scootie_bus::socket_arg(&args[i..]) {
                    socket = path.to_string();
                    i += 1;
                }
            }
            other => {
                // Bare argument: treat as the socket path.
                if !other.starts_with('-') {
                    socket = other.to_string();
                }
            }
        }
        i += 1;
    }
    socket
}

/// Run the `alarm` applet. `args` is the full argv, `args[0]` being the applet
/// name; logging is already initialised by the caller.
pub fn applet_main(args: Vec<String>) -> i32 {
    if matches!(args.get(1).map(String::as_str), Some("-h" | "--help")) {
        println!("usage: {} [--socket PATH]", args[0]);
        return 0;
    }
    log::info!("starting alarm service");
    let socket = parse_socket(&args);

    let path = std::path::PathBuf::from(&socket);
    let mut bus = match scootie_bus::client::Client::connect(&path) {
        Ok(c) => c,
        Err(e) => {
            log::error!("scootie-alarm: cannot connect to {socket}: {e}");
            std::process::exit(1);
        }
    };
    let mut reader = match scootie_bus::client::Client::connect(&path) {
        Ok(c) => c,
        Err(e) => {
            log::error!("scootie-alarm: cannot open the reader connection to {socket}: {e}");
            std::process::exit(1);
        }
    };

    let wall_now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    let mut service = Service::new(ServiceConfig::default());
    if let Err(e) = service.start(&mut bus, 0, wall_now) {
        log::error!("scootie-alarm: startup failed: {e}");
        std::process::exit(1);
    }
    // The reader connection is the one that must carry the subscriptions.
    if let Err(e) = service.subscribe(&mut reader) {
        log::error!("scootie-alarm: subscribe failed: {e}");
        std::process::exit(1);
    }

    let (tx, rx) = mpsc::channel();
    thread::spawn(move || loop {
        match reader.read() {
            Ok(m) => {
                if tx.send(m).is_err() {
                    break;
                }
            }
            Err(_) => {
                if SHUTDOWN.load(Ordering::SeqCst) {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    });

    log::info!("scootie-alarm: running");
    if !install_signal_handlers() {
        log::error!("scootie-alarm: could not install SIGTERM/SIGINT handlers");
    }

    let start = Instant::now();
    loop {
        if SHUTDOWN.load(Ordering::SeqCst) {
            log::info!("scootie-alarm: shutting down");
            service.stop(&mut bus);
            break;
        }
        while let Ok(m) = rx.try_recv() {
            service.handle_inbound(&mut bus, m);
        }
        let now = start.elapsed().as_millis() as u64;
        service.advance_to(now, &mut bus);
        service.pump(&mut bus);
        let sleep = sleep_budget(service.next_deadline(), start.elapsed().as_millis() as u64);
        thread::sleep(Duration::from_millis(sleep));
    }
    0
}

#[cfg(test)]
#[path = "../tests/unit/bin/scootie-alarm.rs"]
mod bin_tests;
