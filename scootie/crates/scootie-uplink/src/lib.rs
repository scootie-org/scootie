//! `scootie-uplink` — the cloud bridge.
//!
//! A WebSocket client to `uplink-server`. It consumes vehicle, modem, and
//! settings state from the bus, publishes uplink status, buffers telemetry and
//! events across an offline gap, and fans remote commands into the `scooter:*`
//! queues. It runs as an explicit, virtual-clock-driven state machine; the
//! socket abstraction is [`device::CloudLink`] ([`ws::WsCloud`] on target for
//! `ws://`/`wss://`, or a scripted implementation in tests).
//!
//! ```text
//! let mut svc = Service::new(ServiceConfig::default());
//! svc.start(&mut bus)?;
//! svc.advance_to(now_ms, &mut bus, &mut link);   // timers: reconnect, keepalive, flush
//! svc.pump(&mut bus, &mut link);                 // drain transport, poll state
//! ```

pub mod bus;
pub mod config;
pub mod device;
pub mod json;
pub mod protocol;
pub mod service;
pub mod topics;
pub mod ws;

pub use service::{Service, ServiceConfig};

// ---------------------------------------------------------------------------
// Applet entry point
//
// Connects to the scootie broker and runs the cloud bridge on a real monotonic
// clock. The WebSocket transport is [`ws::WsCloud`] (`ws://` for loopback,
// `wss://` with the webpki roots on target).
//
// Configuration is read from `/data/uplink-service/uplink.yaml` (or
// `--config PATH`), with `uplink.server_url`, `scooter.identifier`,
// `scooter.token` and `environment`. Explicit flags win over the file; the file
// lives on `/data`, so the token is never part of the image.

use crate::config::FileConfig;
use crate::ws::WsCloud;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The process-wide stop flag. `SIGTERM`/`SIGINT` only store it; the loop
/// notices at its next pass and `Service::stop` closes the link in normal
/// context.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Async-signal-safe: one relaxed atomic store, nothing else.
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

/// Read the YAML config file. An explicitly requested file must exist and be
/// readable; the default path is allowed to be absent on a dev host, where the
/// bridge then reports "no cloud" until configured.
fn load_config(path: &str, explicit: bool) -> FileConfig {
    match fs::read_to_string(path) {
        Ok(text) => config::parse(&text),
        Err(e) if explicit => {
            log::error!("cannot read config {path}: {e}");
            std::process::exit(2);
        }
        Err(e) => {
            log::warn!("config {path} not readable ({e}); using flags/defaults");
            FileConfig::default()
        }
    }
}

/// The applet name from `args[0]`, for usage lines (`cargo run` passes a path).
fn prog_name(args: &[String]) -> &str {
    args.first()
        .and_then(|a| a.rsplit('/').next())
        .unwrap_or("scootie-uplink")
}

/// The uplink applet. `args[0]` is `scootie-uplink` (the multicall binary
/// normalizes it); logging is already initialised by the caller.
pub fn applet_main(args: Vec<String>) -> i32 {
    if matches!(args.get(1).map(String::as_str), Some("-h" | "--help")) {
        println!(
            "usage: {} [--socket PATH] [--config PATH] [--server-url URL] \
[--identifier ID] [--token TOKEN]",
            prog_name(&args)
        );
        return 0;
    }
    let mut socket = scootie_bus::DEFAULT_SOCKET.to_string();
    let mut server_url = String::new();
    let mut identifier = String::new();
    let mut token = String::new();
    let mut config_path: Option<String> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" if i + 1 < args.len() => {
                socket = args[i + 1].clone();
                i += 1;
            }
            "--server-url" if i + 1 < args.len() => {
                server_url = args[i + 1].clone();
                i += 1;
            }
            "--identifier" if i + 1 < args.len() => {
                identifier = args[i + 1].clone();
                i += 1;
            }
            "--token" if i + 1 < args.len() => {
                token = args[i + 1].clone();
                i += 1;
            }
            "--config" if i + 1 < args.len() => {
                config_path = Some(args[i + 1].clone());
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

    let mut bus = match scootie_bus::client::Client::connect(std::path::Path::new(&socket)) {
        Ok(c) => c,
        Err(e) => {
            log::error!("cannot connect to {socket}: {e}");
            std::process::exit(1);
        }
    };

    let explicit = config_path.is_some();
    let path = config_path.unwrap_or_else(|| config::DEFAULT_PATH.to_string());
    let file = load_config(&path, explicit);

    let cfg = ServiceConfig {
        server_url: if server_url.is_empty() {
            file.server_url
        } else {
            server_url
        },
        identifier: if identifier.is_empty() {
            file.identifier
        } else {
            identifier
        },
        token: if token.is_empty() { file.token } else { token },
        client_version: env!("CARGO_PKG_VERSION").to_string(),
        environment: if file.environment.is_empty() {
            "production".to_string()
        } else {
            file.environment
        },
        ..ServiceConfig::default()
    };
    let mut service = Service::new(cfg);
    let mut link = WsCloud::new();

    let start = Instant::now();
    if let Err(e) = service.start(&mut bus) {
        log::error!("start refused: {e}");
        std::process::exit(1);
    }

    let topics = topics::TopicReader::start(std::path::PathBuf::from(&socket));
    log::info!("service running");
    if !install_signal_handlers() {
        log::warn!("could not install SIGTERM/SIGINT handlers");
    }

    loop {
        if SHUTDOWN.load(Ordering::SeqCst) {
            log::info!("service shutting down");
            service.stop(&mut link);
            break;
        }
        let now = start.elapsed().as_millis() as u64;
        service.advance_to(now, &mut bus, &mut link);
        for event in topics.drain() {
            service.topic_event(&event.topic, &event.payload);
        }
        let dropped = topics.take_dropped();
        if dropped > 0 {
            log::warn!(
                "dropped {dropped} broker events (bounded queue/payload limit)"
            );
        }
        service.pump(&mut bus, &mut link);
        std::thread::sleep(Duration::from_millis(250));
    }
    0
}
