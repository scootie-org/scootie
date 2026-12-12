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

pub use bus::Bus;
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
use scootie_bus::{DisconnectPolicy, MirroredClient, StopHandle, WakePipe};
use std::fs;
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// The process-wide stop flag. `SIGTERM`/`SIGINT` only store it; the loop
/// notices immediately via `StopHandle`'s eventfd and `Service::stop` closes
/// the link in normal context.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Upper bound on an idle `poll(2)` wait when no shorter deadline is armed.
const IDLE_CAP_MS: u64 = 60_000;

fn system_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn poll_wait(ws_fd: Option<RawFd>, wake: &WakePipe, stop_fd: RawFd, timeout_ms: u64) {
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
            fd: ws_fd.unwrap_or(-1),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let nfds = if ws_fd.is_some() { 3 } else { 2 };
    let timeout = timeout_ms.min(i32::MAX as u64) as libc::c_int;
    // SAFETY: `fds[..nfds]` is a valid array of `pollfd` structs.
    let rc = unsafe { libc::poll(fds.as_mut_ptr(), nfds, timeout) };
    if rc > 0 && (fds[0].revents & libc::POLLIN) != 0 {
        wake.drain();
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

    let stop = match StopHandle::new() {
        Ok(s) => s,
        Err(e) => {
            log::error!("failed to create shutdown handle: {e}");
            std::process::exit(1);
        }
    };
    let wake = match WakePipe::new() {
        Ok(w) => w,
        Err(e) => {
            log::error!("failed to create wake pipe: {e}");
            std::process::exit(1);
        }
    };
    let mut bus = match MirroredClient::builder(bus::mirror_spec())
        .disconnect_policy(DisconnectPolicy::FallbackToClient)
        .wake(wake.wake_callback())
        .stop(stop.clone())
        .connect(&socket)
    {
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
    service.set_wall_ms(system_time_ms());
    if let Err(e) = service.start(&mut bus) {
        log::error!("start refused: {e}");
        std::process::exit(1);
    }

    let mut topics = topics::TopicReader::start_with_wake(
        std::path::PathBuf::from(&socket),
        Some(wake.wake_callback()),
    );
    log::info!("service running");
    let (sig_ok, _shutdown_guard) = scootie_bus::sys::install_shutdown_stop(&SHUTDOWN, &stop);
    if !sig_ok {
        log::warn!("could not install SIGTERM/SIGINT handlers");
    }

    loop {
        if SHUTDOWN.load(Ordering::SeqCst) {
            log::info!("service shutting down");
            service.stop(&mut link);
            topics.stop();
            stop.stop();
            bus.stop();
            break;
        }
        let now = start.elapsed().as_millis() as u64;
        service.set_wall_ms(system_time_ms());
        service.advance_to(now, &mut bus, &mut link);
        for event in topics.drain() {
            service.topic_event(&event.topic, &event.payload);
        }
        let dropped = topics.take_dropped();
        if dropped > 0 {
            log::warn!("dropped {dropped} broker events (bounded queue/payload limit)");
        }
        service.pump(&mut bus, &mut link);
        let after = start.elapsed().as_millis() as u64;
        let wait_ms = service
            .next_deadline()
            .map(|due| due.saturating_sub(after).clamp(1, IDLE_CAP_MS))
            .unwrap_or(IDLE_CAP_MS);
        poll_wait(link.raw_fd(), &wake, stop.raw_fd(), wait_ms);
    }
    drop(topics);
    drop(bus);
    drop(wake);
    0
}
