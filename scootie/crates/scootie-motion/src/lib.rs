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
// The `motion.prepare-hibernation` RPC is served without stalling the
// deadline-driven main loop (`IDLE_CAP_MS = 500`): a second broker connection
// owns the registered method and forwards each invoke over a channel, and the
// main loop dispatches it through [`bus::Bus`] only when one is queued
// (`Service::serve_rpc_once` itself blocks on the socket, so it must never be
// the loop's idle wait).

use crate::bmx055::{Bmx055, EVDEV_DEVICE};
use crate::bus::Bus;
use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::{Client, Inbound};
use scootie_bus::state_keys_capnp::StateKey;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

/// Idle cap for bus/input servicing (the old loop woke every 20 ms). The
/// sensor/heading/interrupt/apply timers are real work and pull the sleep down
/// to their own deadline.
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

/// A `Bus` that answers `next_invoke` from the reader thread and forwards every
/// other operation to the main connection (the broker accepts an RPC reply on
/// any connection, keyed by the call id).
struct ForwardBus<'a> {
    bus: &'a mut Client,
    invoke: Option<(u64, String, Vec<u8>)>,
}

impl Bus for ForwardBus<'_> {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, String> {
        self.bus.state_get(key)
    }
    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, String> {
        self.bus.state_push(key, fields)
    }
    fn topic_publish(&mut self, topic: &str, payload: &[u8], max_len: u32) -> Result<u64, String> {
        self.bus.topic_publish(topic, payload, max_len)
    }
    fn rpc_register(&mut self, method: &str) -> Result<(), String> {
        self.bus.rpc_register(method)
    }
    fn next_invoke(&mut self) -> Result<(u64, String, Vec<u8>), String> {
        self.invoke
            .take()
            .ok_or_else(|| "no queued rpcInvoke".to_string())
    }
    fn rpc_reply(&mut self, call_id: u64, payload: &[u8], error: &str) -> Result<(), String> {
        self.bus.rpc_reply(call_id, payload, error)
    }
}

/// Register the method on a dedicated connection and forward invokes. The
/// worker never replies itself: the main loop answers so the chip/controller
/// state stays single-threaded.
fn spawn_rpc_reader(socket: &str) -> mpsc::Receiver<(u64, String, Vec<u8>)> {
    let (tx, rx) = mpsc::channel();
    let path = PathBuf::from(socket);
    std::thread::spawn(move || {
        let mut conn = loop {
            match Client::connect(&path) {
                Ok(c) => break c,
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        };
        // Re-registering after `Service::start` moves the broker's handler for
        // this method onto this connection, so the main connection only ever
        // sees responses to its own requests.
        while conn.rpc_register(rpc::METHOD_PREPARE_HIBERNATION).is_err() {
            std::thread::sleep(Duration::from_millis(100));
        }
        loop {
            match conn.read() {
                Ok(Inbound::Invoke(i)) => {
                    if tx.send((i.call_id, i.method, i.payload)).is_err() {
                        return;
                    }
                }
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        }
    });
    rx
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

    let mut cfg = ServiceConfig::default();
    // Configure the default gpio-keys node; the service only calls
    // `int_edge_pending` when configured. A missing node is not an error — the
    // backend reports no edge and the I2C poller covers it.
    cfg.evdev_device = Some(EVDEV_DEVICE.to_string());
    let mut service = Service::new(cfg);
    let mut bus = match Client::connect(&PathBuf::from(&socket)) {
        Ok(c) => c,
        Err(e) => {
            log::error!("scootie-motion: cannot connect to {socket}: {e}");
            std::process::exit(1);
        }
    };
    let mut dev = Bmx055::new();

    let start = Instant::now();
    sync_wall(&mut service);
    service.start(&mut bus, &mut dev);
    bus.forget_rpc_registration(rpc::METHOD_PREPARE_HIBERNATION);
    let rpc_rx = spawn_rpc_reader(&socket);
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }

    loop {
        if SHUTDOWN.load(Ordering::SeqCst) {
            break;
        }
        let now = start.elapsed().as_millis() as u64;
        if let Ok(invoke) = rpc_rx.try_recv() {
            let mut forward = ForwardBus {
                bus: &mut bus,
                invoke: Some(invoke),
            };
            if let Err(e) = service.serve_rpc_once(&mut forward, &mut dev) {
                log::warn!("scootie-motion: rpc: {e}");
            }
        }
        service.advance_to(now, &mut bus, &mut dev);
        sync_wall(&mut service);
        service.pump(&mut bus, &mut dev);
        let sleep = sleep_budget(service.next_deadline(), start.elapsed().as_millis() as u64);
        std::thread::sleep(Duration::from_millis(sleep));
    }
    0
}

#[cfg(test)]
#[path = "../tests/unit/bin/scootie-motion.rs"]
mod bin_tests;
