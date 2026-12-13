//! scootie typed bus — broker, Rust client and wire schema.
//!
//! One `scootie-broker` process runs per board. Callers connect as typed
//! clients over a Unix socket; the broker owns all state, all atomic operations
//! and the clock.
//!
//! Across boards, the same broker links to its peer with [`bridge`]: the owning
//! board's broker accepts TCP (`--bridge-listen`), while the other serves its
//! local `/run/scootie/bus.sock` and relays it over TCP (`--bridge-connect`),
//! carrying the *same* envelope.
//!
//! The wire schema lives in `scootie/schema/` (the shared contract) and is
//! generated into the modules below — do not edit the generated files, run
//! `scootie/schema/gen.sh`.
//!
//! ```
//! use scootie_bus::broker::Broker;
//! use scootie_bus::settings::Schema;
//! let schema = Schema::load();
//! assert!(schema.get("scooter.auto-standby-seconds").is_some());
//! ```

// The crate refers to itself by name in the moved broker test module (the
// paths are identical to what the `scootie-broker` binary used), and the doc
// example above is a `scootie_bus::…` path too.
extern crate self as scootie_bus;

// Generated Cap'n Proto bindings. Present at crate root because the generated
// code refers to its siblings as `crate::state_keys_capnp` etc.
#[allow(clippy::all, dead_code, unused, non_snake_case)]
pub mod settings_capnp {
    include!("gen/settings_capnp.rs");
}
#[allow(clippy::all, dead_code, unused, non_snake_case)]
pub mod state_keys_capnp {
    include!("gen/state_keys_capnp.rs");
}
#[allow(clippy::all, dead_code, unused, non_snake_case)]
pub mod bus_capnp {
    include!("gen/bus_capnp.rs");
}

pub mod args;
pub mod bridge;
pub mod broker;
pub mod client;
pub mod mirror;
pub mod settings;
pub mod sys;
pub mod traits;
pub mod wire;

pub use broker::field_text;
pub use client::{BusError, TaggedMessage};
pub use mirror::{DisconnectPolicy, MirroredClient, MirroredClientBuilder, StateMirror, WakePipe};
pub use sys::{
    checked_deadline, checked_deadline_ms, poll_wait, poll_wait_events, sleep_budget, Epoll,
    StopHandle, MAX_DEADLINE_MS,
};
pub use traits::{
    BrokerStatus, FaultBus, MirrorMeta, QueueBus, RpcBus, SetBus, StateBus, StatusBus, TopicBus,
    TransactionBus,
};

// The generated enum is more useful as a map key in the broker. Derived `Eq`
// stays; `Hash`/`Ord` are the discriminant, which is what the schema orders by.
impl std::hash::Hash for state_keys_capnp::StateKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (*self as u16).hash(state)
    }
}
impl PartialOrd for state_keys_capnp::StateKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for state_keys_capnp::StateKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (*self as u16).cmp(&(*other as u16))
    }
}

/// Who issued a queued command.
///
/// On the wire only *remote* origin is tagged, and only on the vehicle command
/// queues that a consumer authorizes. The encoding lives once, in
/// [`client::Client::queue_send_tagged`] /
/// [`client::Client::queue_receive_tagged`]:
///
/// * local (and untagged) — the payload is the command verb, unchanged;
/// * remote — `[tag: u8][scopes: u16 LE][verb…]` with tag `0x01` owner,
///   `0x02` guest, `0x03` anonymous, i.e. `role` *is* the tag byte.
///
/// A tag is decoded only when the first byte is `0x01..=0x03` **and** a
/// non-empty verb follows; every other payload (including one starting at
/// `0x20` or a two-byte payload whose first byte is `0x01`) is
/// [`Origin::Local`] with its bytes untouched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Sent by code holding a local bus client; on the wire, untagged.
    Local,
    /// Sent on behalf of a peer over the BLE tunnel. `role` is the on-wire
    /// role code (`1` owner, `2` guest, `3` anonymous).
    Remote { role: u8, scopes: u16 },
}

/// The socket the broker owns by default.
pub const DEFAULT_SOCKET: &str = "/run/scootie/bus.sock";
/// The settings file the broker seeds from and persists to.
pub const DEFAULT_SETTINGS_FILE: &str = "/data/settings.toml";

/// The path of the first `--socket PATH` pair in `args`.
///
/// Every service entry point accepts this one flag; each keeps its own usage
/// text and exit codes. A trailing `--socket` with no value yields `None`, so
/// the caller's own parse (and its diagnostic) still decides what happens.
pub fn socket_arg(args: &[String]) -> Option<&str> {
    let i = args.iter().position(|a| a == "--socket")?;
    args.get(i + 1).map(String::as_str)
}

/// Extract the `who` of a `power:inhibits` member under the shared grammar
/// (`who[:block|block-except-last-ditch|delay|suspend-only]`; no suffix means
/// `block`). An unknown suffix stays part of `who`, preserving names that
/// contain `:`.
pub fn inhibitor_who(member: &str) -> &str {
    match member.rsplit_once(':') {
        Some((who, "block" | "block-except-last-ditch" | "delay" | "suspend-only")) => who,
        _ => member,
    }
}

/// True when `v` is a canonical 36-character hyphenated UUID
/// (`8-4-4-4-12` ASCII hex digits).
pub fn is_canonical_uuid(v: &str) -> bool {
    let b = v.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// Wire name of a state key, from the generated registry const — the registry
/// is the single source of truth, so this never drifts from the schema.
pub fn state_key_wire(key: state_keys_capnp::StateKey) -> String {
    if let Ok(reg) = state_keys_capnp::REGISTRY.get() {
        for d in reg.iter() {
            if d.get_key().ok() == Some(key) {
                if let Ok(w) = d.get_wire().and_then(|t| Ok(t.to_str()?)) {
                    return w.to_string();
                }
            }
        }
    }
    format!("{key:?}")
}

/// Resolve a wire key name (e.g. `battery:0`) to its typed handle, or `None` if
/// it is not in the registry.
pub fn state_key_from_wire(wire: &str) -> Option<state_keys_capnp::StateKey> {
    let reg = state_keys_capnp::REGISTRY.get().ok()?;
    for d in reg.iter() {
        let Ok(w) = d.get_wire().and_then(|t| Ok(t.to_str()?)) else {
            continue;
        };
        if w == wire {
            return d.get_key().ok();
        }
    }
    None
}

mod connection;

// ---------------------------------------------------------------------------
// Applet entry point (the `broker` applet)
// ---------------------------------------------------------------------------
//
// `scootie-broker` — the per-board typed bus broker.
//
// Startup order is the settings barrier: the settings capability is seeded from
// `/data/settings.toml` **before** the socket is bound, so a client that can
// connect can never observe an unseeded settings state.
//
// Two cross-board bridge roles, both carrying the same envelope as the local
// UDS:
//
// * `--bridge-listen <addr>` — this broker additionally accepts TCP bus
//   connections, so the peer board's bridge can reach it over `usb0`/PPP.
// * `--bridge-connect <addr>` — this process **is** the bridge: it serves the
//   local `/run/scootie/bus.sock` and relays every client to the peer broker over
//   TCP. It owns no state (the owning board's broker is authoritative).

use std::path::PathBuf;
use std::process::exit;
use std::sync::Arc;

use crate::broker::Broker;
use crate::settings::Schema;

/// The command line the broker accepts, shared by `--help` (stdout, exit 0)
/// and an unknown argument (stderr, exit 2).
const USAGE: &str = "usage: scootie-broker [--socket PATH] [--settings-file PATH]\n\x20                    [--bridge-listen ADDR | --bridge-connect ADDR]";

/// The broker's parsed command line.
#[derive(Debug)]
struct BrokerArgs {
    socket: PathBuf,
    settings_file: PathBuf,
    bridge_listen: Option<String>,
    bridge_connect: Option<String>,
}

/// Parse the applet argv after `args[0]`: each flag consumes its value, and a
/// missing value or unknown token returns `Err(token)` (or `Err("--help")` for
/// help requests; `applet_main` handles `ArgError::Help` directly).
#[cfg(test)]
fn parse_args(args: &[String]) -> Result<BrokerArgs, String> {
    match parse_broker_args(args) {
        Ok(parsed) => Ok(parsed),
        Err(args::ArgError::Help) => Err("--help".to_string()),
        Err(
            args::ArgError::MissingValue(tok)
            | args::ArgError::UnknownFlag(tok)
            | args::ArgError::UnexpectedPositional(tok),
        ) => Err(tok),
        Err(args::ArgError::InvalidValue { flag, .. }) => Err(flag),
    }
}

fn parse_broker_args(args: &[String]) -> Result<BrokerArgs, args::ArgError> {
    let mut parsed = BrokerArgs {
        socket: PathBuf::from(DEFAULT_SOCKET),
        settings_file: PathBuf::from(DEFAULT_SETTINGS_FILE),
        bridge_listen: None,
        bridge_connect: None,
    };
    let mut parser = args::Parser::new(args);
    while let Some(arg) = parser.next_arg()? {
        match arg {
            args::Arg::Flag(flag) => match flag.as_ref() {
                "--socket" => parsed.socket = PathBuf::from(parser.take_value("--socket")?),
                "--settings-file" => {
                    parsed.settings_file = PathBuf::from(parser.take_value("--settings-file")?);
                }
                "--bridge-listen" => {
                    parsed.bridge_listen = Some(parser.take_value("--bridge-listen")?);
                }
                "--bridge-connect" => {
                    parsed.bridge_connect = Some(parser.take_value("--bridge-connect")?);
                }
                other => return Err(parser.unknown_flag(other)),
            },
            args::Arg::Positional(other) => {
                return Err(args::ArgError::UnexpectedPositional(other.to_string()));
            }
        }
    }
    Ok(parsed)
}

/// Run the `broker` applet. `args` is the full argv, `args[0]` being the applet
/// name; logging is already initialised by the caller.
pub fn applet_main(args: Vec<String>) -> i32 {
    let rest: &[String] = args.get(1..).unwrap_or(&[]);
    let BrokerArgs {
        socket,
        settings_file,
        bridge_listen,
        bridge_connect,
    } = match parse_broker_args(rest) {
        Ok(parsed) => parsed,
        Err(args::ArgError::Help) => {
            println!("{USAGE}");
            return 0;
        }
        Err(err) => {
            let tok = match &err {
                args::ArgError::MissingValue(t)
                | args::ArgError::UnknownFlag(t)
                | args::ArgError::UnexpectedPositional(t) => t.as_str(),
                args::ArgError::InvalidValue { flag, .. } => flag.as_str(),
                args::ArgError::Help => "--help",
            };
            eprintln!("scootie-broker: unknown argument {tok:?}");
            eprintln!("{USAGE}");
            exit(2);
        }
    };

    if bridge_listen.is_some() && bridge_connect.is_some() {
        log::error!(target: "scootie_broker", "scootie-broker: FATAL: --bridge-listen and --bridge-connect are different roles");
        exit(2);
    }

    let stop = match StopHandle::new() {
        Ok(s) => s,
        Err(e) => {
            log::error!(target: "scootie_broker", "scootie-broker: FATAL: eventfd: {e}");
            exit(1);
        }
    };
    static SHUTDOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let (_sig_ok, _shutdown_guard) = sys::install_shutdown_stop(&SHUTDOWN, &stop);

    // Bridge role: serve the local UDS, raw-forward to the peer over TCP (no
    // local state — the peer broker is authoritative).
    if let Some(peer) = bridge_connect {
        let listener = match broker::bind(&socket) {
            Ok(l) => l,
            Err(e) => {
                log::error!(target: "scootie_broker", "scootie-broker: FATAL: bind {}: {e}", socket.display());
                exit(1);
            }
        };
        log::info!(
            target: "scootie_broker",
            "scootie-broker: bridging {} → {peer}",
            socket.display()
        );
        if let Err(e) = bridge::serve_bridge_until(&peer, listener, stop) {
            log::error!(target: "scootie_broker", "scootie-broker: bridge: {e}");
            exit(1);
        }
        return 0;
    }

    // A malformed /data/settings.toml must not brick the board with a broker
    // restart loop. Quarantine a malformed-but-readable file (so a technician
    // can inspect it) and seed schema defaults; the next accepted write
    // persists a fresh file. A store read/move failure is degraded, not fatal:
    // seed defaults in memory and let the persist path raise
    // `system/data-store-unwritable` on the first real write.
    if let Err(e) = quarantine_malformed_settings(&settings_file) {
        log::warn!(target: "scootie_broker", "scootie-broker: settings store degraded: {e}; seeding schema defaults in memory");
    }

    let broker = Arc::new(Broker::new(Schema::load(), settings_file.clone()));
    match broker.seed_settings() {
        Ok(n) => log::info!(
            "scootie-broker: seeded {n} settings fields from {}",
            settings_file.display()
        ),
        Err(e) => {
            // Store failures are handled inside `seed_settings`; this is a
            // programming/unexpected error. Bind anyway (never leave the board
            // without a bus) and report it loudly.
            log::error!(target: "scootie_broker", "scootie-broker: seeding failed: {e}; starting with whatever was seeded");
        }
    }

    // The cross-board listener is bound **after** seeding too, so the
    // barrier holds for a bridged client exactly as for a local one.
    let tcp_listener = if let Some(addr) = bridge_listen {
        let listener = match std::net::TcpListener::bind(&addr) {
            Ok(l) => l,
            Err(e) => {
                log::error!(target: "scootie_broker", "scootie-broker: FATAL: bridge bind {addr}: {e}");
                exit(1);
            }
        };
        match listener.local_addr() {
            Ok(a) => {
                log::info!(target: "scootie_broker", "scootie-broker: bridge listening on {a}")
            }
            Err(_) => {
                log::info!(target: "scootie_broker", "scootie-broker: bridge listening on {addr}")
            }
        }
        Some(listener)
    } else {
        None
    };

    let listener = match broker::bind(&socket) {
        Ok(l) => l,
        Err(e) => {
            log::error!(target: "scootie_broker", "scootie-broker: FATAL: bind {}: {e}", socket.display());
            exit(1);
        }
    };
    log::info!(target: "scootie_broker", "scootie-broker: listening on {}", socket.display());
    if let Err(e) = broker::serve_listeners(broker, Some(listener), tcp_listener, stop) {
        log::error!(target: "scootie_broker", "scootie-broker: {e}");
        exit(1);
    }
    0
}

/// Move a settings file that is not valid TOML aside, so `seed_settings` then
/// sees no file and seeds the schema defaults (the factory-reset path).
///
/// An absent or empty file is already that path and is left alone. A read error
/// other than absence — permissions, a failing device — is *not* papered over:
/// the caller reports degraded operation and seeds defaults in memory. A store
/// failure is also exposed through the broker fault state.
///
/// The file is renamed, not deleted: a technician needs the bytes that failed
/// to see why (a truncated write after power loss is the ordinary cause).
fn quarantine_malformed_settings(path: &std::path::Path) -> Result<(), String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("reading {}: {e}", path.display())),
    };
    if text.trim().is_empty() {
        return Ok(());
    }
    if toml::from_str::<toml::map::Map<String, toml::Value>>(&text).is_ok() {
        return Ok(());
    }
    let bad = path.with_extension("toml.bad");
    std::fs::rename(path, &bad).map_err(|e| {
        format!(
            "moving malformed {} aside to {}: {e}",
            path.display(),
            bad.display()
        )
    })?;
    log::warn!(
        target: "scootie_broker",
        "scootie-broker: {} is not valid TOML; moved it to {} and seeding schema defaults",
        path.display(),
        bad.display()
    );
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/bin/scootie-broker.rs"]
mod bin_tests;

#[cfg(test)]
#[path = "../tests/unit/bus_helpers.rs"]
mod bus_helpers_tests;
