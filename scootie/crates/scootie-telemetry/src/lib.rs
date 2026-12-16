//! `scootie-telemetry` — the cloud bridge.
//!
//! A WebSocket client to `uplink-server`. It consumes vehicle, modem, and
//! settings state from the bus, publishes cloud connectivity status, retains events until
//! the server acknowledges them, and fans remote commands into the `scooter:*`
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
pub mod codec;
pub mod config;
pub mod device;
pub mod history;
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
// Cloud configuration comes from bus settings `cloud.*`. A legacy
// `/data/uplink-service/uplink.yaml` (and the development `--config` flag) is
// still parsed once when settings lack `cloud.enabled`; migration seeds the
// settings hash and renames the legacy file rather than creating a new file.
// Non-empty CLI flags override settings/file values.

use crate::config::FileConfig;
use crate::device::CloudLink;
use crate::history::HistoryConfig;
use crate::ws::WsCloud;
use scootie_bus::args::{prog_name, Arg, ArgError, Parser};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{sleep_budget, DisconnectPolicy, MirroredClient, StopHandle, WakePipe};
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// The process-wide stop flag. `SIGTERM`/`SIGINT` only store it; the loop
/// notices immediately via `StopHandle`'s eventfd and `Service::stop` closes
/// the link in normal context.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Upper bound on an idle `poll(2)` wait when no shorter deadline is armed.
const IDLE_CAP_MS: u64 = 60_000;
const OS_RELEASE_PATH: &str = "/etc/os-release";

fn parse_os_release_version(text: &str) -> Option<String> {
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix("VERSION_ID=") else {
            continue;
        };
        let value = rest.trim().trim_matches(|c| c == '"' || c == '\'').trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

fn firmware_version_from(path: &str) -> String {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| parse_os_release_version(&text))
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string())
}

fn system_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A 31-bit per-boot nonce seeds event IDs so a reboot cannot reuse IDs the
/// cloud has already stored for this scooter. Prefer kernel entropy and fall
/// back to host boot id plus the process id and wall clock.
fn boot_event_nonce() -> u32 {
    let mut random = [0u8; 4];
    if let Ok(mut file) = fs::File::open("/dev/urandom") {
        if file.read_exact(&mut random).is_ok() {
            let nonce = u32::from_le_bytes(random) & 0x7fff_ffff;
            if nonce != 0 {
                return nonce;
            }
        }
    }
    let mut boot = [0u8; 36];
    let boot_len = fs::File::open("/proc/sys/kernel/random/boot_id")
        .ok()
        .and_then(|mut file| file.read(&mut boot).ok())
        .unwrap_or(0);
    let mut hash: u32 = 0x811c_9dc5;
    for byte in &boot[..boot_len] {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash ^= std::process::id();
    let wall = system_time_ms();
    hash ^= wall as u32 ^ (wall >> 32) as u32;
    let nonce = hash & 0x7fff_ffff;
    if nonce == 0 {
        1
    } else {
        nonce
    }
}

/// Stable per-boot id for history samples, derived from the kernel boot id.
/// Falls back to random entropy if the boot id is unavailable.
fn history_boot_id() -> u32 {
    let mut boot = [0u8; 36];
    let len = fs::File::open("/proc/sys/kernel/random/boot_id")
        .ok()
        .and_then(|mut file| file.read(&mut boot).ok())
        .unwrap_or(0);
    if len == 0 {
        return boot_event_nonce();
    }
    let mut hash: u32 = 0x811c_9dc5;
    for byte in &boot[..len] {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    let id = hash & 0x7fff_ffff;
    if id == 0 {
        1
    } else {
        id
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

fn read_cloud_settings(bus: &mut impl bus::Bus) -> config::CloudSettings {
    let Ok(hash) = bus.state_get(StateKey::Settings) else {
        return config::CloudSettings::default();
    };
    let mut fields = std::collections::BTreeMap::new();
    for key in [
        config::KEY_CLOUD_ENABLED,
        config::KEY_CLOUD_SERVER_URL,
        config::KEY_CLOUD_IDENTIFIER,
        config::KEY_CLOUD_TOKEN,
    ] {
        if let Some(value) = hash.get(key) {
            fields.insert(key.to_string(), value.to_string());
        }
    }
    config::CloudSettings::from_fields(&fields)
}

/// The telemetry applet. `args[0]` is `scootie-telemetry` (the multicall binary
/// normalizes it); logging is already initialised by the caller.
pub fn applet_main(args: Vec<String>) -> i32 {
    let mut socket = scootie_bus::DEFAULT_SOCKET.to_string();
    let mut server_url = String::new();
    let mut identifier = String::new();
    let mut token = String::new();
    let mut config_path: Option<String> = None;
    let mut data_dir = history::DEFAULT_DATA_DIR.to_string();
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
                "--server-url" => {
                    if let Ok(v) = parser.take_value("--server-url") {
                        server_url = v;
                    }
                }
                "--identifier" => {
                    if let Ok(v) = parser.take_value("--identifier") {
                        identifier = v;
                    }
                }
                "--token" => {
                    if let Ok(v) = parser.take_value("--token") {
                        token = v;
                    }
                }
                "--config" => {
                    if let Ok(v) = parser.take_value("--config") {
                        config_path = Some(v);
                    }
                }
                "--data-dir" => {
                    if let Ok(v) = parser.take_value("--data-dir") {
                        data_dir = v;
                    }
                }
                other => {
                    let _ = parser.unknown_flag(other);
                }
            },
            Ok(Some(Arg::Positional(pos))) => {
                socket = pos.to_string();
            }
            Err(ArgError::Help) => {
                println!(
                    "usage: {} [--socket PATH] [--data-dir DIR] [--config PATH] \
[--server-url URL] [--identifier ID] [--token TOKEN]",
                    prog_name(&args, "scootie-telemetry")
                );
                return 0;
            }
            Err(_) => {}
        }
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
        .sync_own_writes(std::time::Duration::from_millis(20))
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

    let file = if let Some(path) = config_path {
        load_config(&path, true)
    } else {
        match config::migrate_legacy_config(&mut bus, std::path::Path::new(config::LEGACY_PATH)) {
            Ok(_) => {}
            Err(e) => log::warn!("legacy config migration failed: {e}"),
        }
        FileConfig::default()
    };

    let cli = FileConfig {
        server_url,
        identifier,
        token,
        environment: String::new(),
    };
    let cloud_settings = read_cloud_settings(&mut bus);
    let endpoint = config::resolve_endpoint(&cli, &file, &cloud_settings);
    let base_cfg = ServiceConfig {
        client_version: firmware_version_from(OS_RELEASE_PATH),
        environment: if file.environment.is_empty() {
            "production".to_string()
        } else {
            file.environment.clone()
        },
        history: Some(HistoryConfig {
            data_dir: PathBuf::from(&data_dir),
            boot_id: history_boot_id(),
        }),
        ..ServiceConfig::default()
    };
    let cfg = ServiceConfig {
        enabled: endpoint.enabled,
        server_url: endpoint.server_url.clone(),
        identifier: endpoint.identifier.clone(),
        token: endpoint.token.clone(),
        ..base_cfg.clone()
    };
    let mut current_endpoint = endpoint;
    let mut last_cloud_settings = cloud_settings;
    let mut service = Service::new(cfg);
    service.set_boot_nonce(boot_event_nonce());
    let mut link = WsCloud::with_wake(wake.wake_callback());

    let start = Instant::now();
    service.set_wall_ms(system_time_ms());
    service.set_boottime_ms(scootie_bus::sys::try_boottime_ms().unwrap_or(0));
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
        let settings = read_cloud_settings(&mut bus);
        if settings != last_cloud_settings {
            last_cloud_settings = settings;
            let endpoint = config::resolve_endpoint(&cli, &file, &last_cloud_settings);
            if endpoint != current_endpoint {
                current_endpoint = endpoint.clone();
                let cfg = ServiceConfig {
                    enabled: endpoint.enabled,
                    server_url: endpoint.server_url,
                    identifier: endpoint.identifier,
                    token: endpoint.token,
                    ..base_cfg.clone()
                };
                service.reconfigure(cfg, &mut bus, &mut link);
            }
        }
        let now = start.elapsed().as_millis() as u64;
        service.set_wall_ms(system_time_ms());
        service.set_boottime_ms(scootie_bus::sys::try_boottime_ms().unwrap_or(now));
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
        let wait_ms = sleep_budget(service.next_deadline(), after, IDLE_CAP_MS);
        let events = libc::POLLIN | if link.wants_flush() { libc::POLLOUT } else { 0 };
        let mut extra: [(std::os::unix::io::RawFd, i16); 2] = [(-1, 0); 2];
        let mut extra_len = 0usize;
        if let Some(fd) = link.raw_fd() {
            extra[extra_len] = (fd, events);
            extra_len += 1;
        }
        if let Some(fd) = bus.cmd_raw_fd() {
            extra[extra_len] = (fd, libc::POLLIN);
            extra_len += 1;
        }
        let mask = scootie_bus::poll_wait_events(
            &extra[..extra_len],
            wake.raw_fd(),
            stop.raw_fd(),
            wait_ms,
        );
        if (mask & scootie_bus::sys::POLL_WAKE) != 0 {
            wake.drain();
        }
    }
    drop(topics);
    drop(bus);
    drop(wake);
    0
}

#[cfg(test)]
mod version_tests {
    use super::*;

    #[test]
    fn os_release_version_parses_quoted_unquoted_and_falls_back() {
        assert_eq!(
            parse_os_release_version("NAME=\"Scootie OS\"\nVERSION_ID=\"v1.4.2\"\n"),
            Some("v1.4.2".to_string())
        );
        assert_eq!(
            parse_os_release_version("VERSION_ID='nightly-20260401-abc'\n"),
            Some("nightly-20260401-abc".to_string())
        );
        assert_eq!(
            parse_os_release_version("VERSION_ID=2.0.0\n"),
            Some("2.0.0".to_string())
        );
        assert_eq!(parse_os_release_version("VERSION_ID=\"\"\n"), None);
        assert_eq!(parse_os_release_version("NAME=Scootie\n"), None);

        let missing = std::env::temp_dir().join(format!(
            "scootie-telemetry-missing-os-release-{}",
            std::process::id()
        ));
        let _ = fs::remove_file(&missing);
        assert_eq!(
            firmware_version_from(missing.to_str().unwrap()),
            env!("CARGO_PKG_VERSION")
        );

        let present = std::env::temp_dir().join(format!(
            "scootie-telemetry-os-release-{}",
            std::process::id()
        ));
        fs::write(&present, "ID=scootie\nVERSION_ID=\"v1.9.0\"\n").unwrap();
        assert_eq!(firmware_version_from(present.to_str().unwrap()), "v1.9.0");
        let _ = fs::remove_file(&present);
    }
}
