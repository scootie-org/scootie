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

use crate::bus::live_bus_builder;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The process-wide stop flag. `SIGTERM`/`SIGINT` only store it; the loop
/// notices at its next pass and runs `Service::stop` in normal context.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Idle cap: maximum wait when no timer is nearer; watched state changes and
/// inbound topic notifications wake earlier.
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

    let wake = Arc::new((Mutex::new(0u64), Condvar::new()));
    let wake_for_mirror = Arc::clone(&wake);
    let mirror_wake = Arc::new(move || {
        let (lock, cvar) = &*wake_for_mirror;
        if let Ok(mut seq) = lock.lock() {
            *seq = seq.wrapping_add(1);
            cvar.notify_all();
        }
    });

    let stop = match scootie_bus::StopHandle::new() {
        Ok(s) => s,
        Err(e) => {
            log::error!("scootie-alarm: cannot create stop handle: {e}");
            std::process::exit(1);
        }
    };

    let path = std::path::PathBuf::from(&socket);
    let mut bus = match live_bus_builder()
        .wake(mirror_wake)
        .stop(stop.clone())
        .connect(&path)
    {
        Ok(b) => b,
        Err(e) => {
            log::error!("scootie-alarm: cannot connect to {socket}: {e}");
            std::process::exit(1);
        }
    };
    let mut reader = match scootie_bus::client::Client::connect(&path) {
        Ok(c) => c,
        Err(e) => {
            log::error!("scootie-alarm: cannot open the reader connection to {socket}: {e}");
            bus.stop();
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
        bus.stop();
        std::process::exit(1);
    }
    // The reader connection is the one that must carry the subscriptions.
    if let Err(e) = service.subscribe(&mut reader) {
        log::error!("scootie-alarm: subscribe failed: {e}");
        bus.stop();
        std::process::exit(1);
    }

    let (tx, rx) = mpsc::channel();
    let wake_for_reader = Arc::clone(&wake);
    let stop_for_reader = stop.clone();
    thread::spawn(move || loop {
        if SHUTDOWN.load(Ordering::SeqCst) || stop_for_reader.is_stopped() {
            break;
        }
        match reader.next_notification_interruptible(stop_for_reader.raw_fd()) {
            Ok(Some(n)) => {
                if tx
                    .send(scootie_bus::client::Inbound::Notification(n))
                    .is_err()
                {
                    break;
                }
                let (lock, cvar) = &*wake_for_reader;
                if let Ok(mut seq) = lock.lock() {
                    *seq = seq.wrapping_add(1);
                    cvar.notify_all();
                }
            }
            Ok(None) => break,
            Err(scootie_bus::BusError::Idle) => {
                continue;
            }
            Err(err) => {
                if SHUTDOWN.load(Ordering::SeqCst) || stop_for_reader.is_stopped() {
                    break;
                }
                log::warn!("scootie-alarm: reader error: {err}");
                thread::sleep(Duration::from_millis(100));
            }
        }
    });

    log::info!("scootie-alarm: running");
    let (sig_ok, _shutdown_guard) = scootie_bus::sys::install_shutdown_stop(&SHUTDOWN, &stop);
    if !sig_ok {
        log::error!("scootie-alarm: could not install SIGTERM/SIGINT handlers");
    }

    let start = Instant::now();
    loop {
        if SHUTDOWN.load(Ordering::SeqCst) {
            log::info!("scootie-alarm: shutting down");
            service.stop(&mut bus);
            bus.stop();
            break;
        }
        let wake_seq = wake.0.lock().map(|g| *g).unwrap_or(0);
        while let Ok(m) = rx.try_recv() {
            service.handle_inbound(&mut bus, m);
        }
        let now = start.elapsed().as_millis() as u64;
        service.advance_to(now, &mut bus);
        service.pump(&mut bus);
        let wait_ms = sleep_budget(service.next_deadline(), start.elapsed().as_millis() as u64);
        wait_wake(&wake, wake_seq, Duration::from_millis(wait_ms));
    }
    0
}

fn wait_wake(wake: &(Mutex<u64>, Condvar), since_seq: u64, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let Ok(mut seq) = wake.0.lock() else {
        return;
    };
    while *seq == since_seq && !SHUTDOWN.load(Ordering::SeqCst) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let Ok((guard, res)) = wake.1.wait_timeout(seq, remaining) else {
            break;
        };
        seq = guard;
        if res.timed_out() {
            break;
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/bin/scootie-alarm.rs"]
mod bin_tests;
