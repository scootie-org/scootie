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
pub use service::{is_hibernating_imminent, AlarmError, Service, ServiceConfig};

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

use crate::bus::{live_bus_builder, T_INTERRUPT, T_VEHICLE};
use scootie_bus::args::{parse_socket_only, ParseOutcome};
use scootie_bus::{poll_wait, sleep_budget, BusError, StopHandle, WakePipe};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The process-wide stop flag. `SIGTERM`/`SIGINT` set it and signal the
/// `StopHandle` eventfd so `poll_wait` and the topic reader wake immediately.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

const USAGE: &str = "usage: scootie-alarm [--socket PATH]";

/// Idle cap: maximum wait when no timer is nearer; watched state changes and
/// inbound topic notifications wake earlier.
const IDLE_CAP_MS: u64 = 60_000;

/// Initial reconnect backoff after a topic-reader disconnect.
const READER_BACKOFF_INITIAL: Duration = Duration::from_millis(50);
/// Maximum reconnect backoff for the topic-reader thread.
const READER_BACKOFF_MAX: Duration = Duration::from_secs(2);

fn subscribe_topics(
    client: &mut scootie_bus::client::Client,
    last_seq: &HashMap<String, u64>,
) -> Result<(), BusError> {
    for topic in [T_INTERRUPT, T_VEHICLE] {
        let from_seq = last_seq
            .get(topic)
            .map_or(u64::MAX, |s| s.saturating_add(1));
        client.topic_subscribe(topic, from_seq)?;
    }
    Ok(())
}

/// Spawn the background topic reader. On any read error it drops the dead
/// connection, waits with exponential backoff (50 ms..2 s, immediately woken on
/// `stop` / `SIGTERM`), reconnects a fresh [`scootie_bus::client::Client`], and
/// re-subscribes to `motion:interrupt` and `vehicle` starting after the last
/// seen sequence number per topic.
fn spawn_topic_reader(
    path: PathBuf,
    initial_reader: scootie_bus::client::Client,
    tx: mpsc::Sender<scootie_bus::client::Inbound>,
    wake: Arc<dyn Fn() + Send + Sync>,
    stop: StopHandle,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut reader = Some(initial_reader);
        let mut backoff = READER_BACKOFF_INITIAL;
        let mut last_seq: HashMap<String, u64> = HashMap::new();

        loop {
            if SHUTDOWN.load(Ordering::SeqCst) || stop.is_stopped() {
                break;
            }
            let client = match reader.as_mut() {
                Some(c) => c,
                None => match scootie_bus::client::Client::connect(&path)
                    .map_err(|e| BusError::Disconnected(e.to_string()))
                    .and_then(|mut c| {
                        subscribe_topics(&mut c, &last_seq)?;
                        Ok(c)
                    }) {
                    Ok(c) => {
                        log::info!("scootie-alarm: topic reader reconnected");
                        backoff = READER_BACKOFF_INITIAL;
                        reader.insert(c)
                    }
                    Err(err) => {
                        if SHUTDOWN.load(Ordering::SeqCst) || stop.is_stopped() {
                            break;
                        }
                        log::warn!(
                            "scootie-alarm: topic reader reconnect failed ({err}); retrying in {} ms",
                            backoff.as_millis()
                        );
                        if stop.wait_timeout(backoff) {
                            break;
                        }
                        backoff = (backoff * 2).min(READER_BACKOFF_MAX);
                        continue;
                    }
                },
            };

            match client.next_notification_interruptible(stop.raw_fd()) {
                Ok(Some(n)) => {
                    backoff = READER_BACKOFF_INITIAL;
                    if let scootie_bus::client::Notification::TopicEntry {
                        ref topic, seq, ..
                    } = n
                    {
                        last_seq.insert(topic.clone(), seq);
                    }
                    if tx
                        .send(scootie_bus::client::Inbound::Notification(n))
                        .is_err()
                    {
                        break;
                    }
                    wake();
                }
                Ok(None) => break,
                Err(err) => {
                    // Drop the disconnected client so the next iteration dials
                    // a fresh socket and re-subscribes to all topics.
                    reader = None;
                    if SHUTDOWN.load(Ordering::SeqCst) || stop.is_stopped() {
                        break;
                    }
                    log::warn!(
                        "scootie-alarm: topic reader error ({err}); reconnecting in {} ms",
                        backoff.as_millis()
                    );
                    if stop.wait_timeout(backoff) {
                        break;
                    }
                    backoff = (backoff * 2).min(READER_BACKOFF_MAX);
                }
            }
        }
    })
}

/// Run the `alarm` applet. `args` is the full argv, `args[0]` being the applet
/// name; logging is already initialised by the caller.
pub fn applet_main(args: Vec<String>) -> i32 {
    let socket = match parse_socket_only(&args, "scootie-alarm", None, USAGE) {
        ParseOutcome::Parsed(s) => s,
        ParseOutcome::Help => {
            println!("{USAGE}");
            return 0;
        }
        ParseOutcome::Error(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    log::info!("starting alarm service");

    let wake = match WakePipe::new() {
        Ok(w) => w,
        Err(e) => {
            log::error!("scootie-alarm: cannot create wake pipe: {e}");
            std::process::exit(1);
        }
    };

    let stop = match StopHandle::new() {
        Ok(s) => s,
        Err(e) => {
            log::error!("scootie-alarm: cannot create stop handle: {e}");
            std::process::exit(1);
        }
    };

    let path = PathBuf::from(&socket);
    let mut bus = match live_bus_builder()
        .wake(wake.wake_callback())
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
    // Subscribe before consuming durable wake state so live interrupts emitted
    // during startup cannot be missed in the gap.
    if let Err(e) = service.subscribe(&mut reader) {
        log::error!("scootie-alarm: subscribe failed: {e}");
        bus.stop();
        std::process::exit(1);
    }
    if let Err(e) = service.start(&mut bus, 0, wall_now) {
        log::error!("scootie-alarm: startup failed: {e}");
        bus.stop();
        std::process::exit(1);
    }

    let (tx, rx) = mpsc::channel();
    let reader_handle = spawn_topic_reader(path, reader, tx, wake.wake_callback(), stop.clone());

    let (sig_ok, _shutdown_guard) = scootie_bus::sys::install_shutdown_stop(&SHUTDOWN, &stop);
    if !sig_ok {
        log::error!("scootie-alarm: could not install SIGTERM/SIGINT handlers");
    }
    log::info!("scootie-alarm: running");

    let start = Instant::now();
    loop {
        if SHUTDOWN.load(Ordering::SeqCst) || stop.is_stopped() {
            log::info!("scootie-alarm: shutting down");
            stop.stop();
            service.stop(&mut bus);
            bus.stop();
            let _ = reader_handle.join();
            break;
        }
        wake.drain();
        let now = start.elapsed().as_millis() as u64;
        service.advance_to(now, &mut bus);
        while let Ok(m) = rx.try_recv() {
            service.handle_inbound(&mut bus, m);
        }
        service.pump(&mut bus);
        service.advance_to(start.elapsed().as_millis() as u64, &mut bus);
        let wait_ms = sleep_budget(
            service.next_deadline(),
            start.elapsed().as_millis() as u64,
            IDLE_CAP_MS,
        );
        poll_wait(&[], wake.raw_fd(), stop.raw_fd(), wait_ms);
    }
    0
}

#[cfg(test)]
#[path = "../tests/unit/bin/scootie-alarm.rs"]
mod bin_tests;
