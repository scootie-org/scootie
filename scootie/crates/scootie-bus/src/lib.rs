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

pub mod bridge;
pub mod broker;
pub mod client;
pub mod mirror;
pub mod nav;
pub mod settings;
pub mod sys;
pub mod wire;

pub use client::BusError;
pub use mirror::{DisconnectPolicy, MirroredClient, MirroredClientBuilder, StateMirror, WakePipe};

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

/// Proof that its holder owns a client for an accepted connection to the local
/// bus socket.
///
/// The field is private and there is no public constructor: the only producer
/// is [`client::Client::connect`] (minting happens in the constructor, and
/// [`client::Client::local_token`] hands the seal out). The seal therefore
/// cannot be forged by any other crate — in particular a remote principal,
/// which never holds a local bus client, cannot obtain one. Its sole consumer
/// is `scootie_access::Principal::local`, the only way to reach `Path::Local`.
///
/// Deliberately neither `Clone`, `Copy` nor `Default`: a seal that could be
/// duplicated or conjured from nowhere would not be a seal.
///
/// ```compile_fail
/// // The field is private to `scootie-bus`: no external struct literal.
/// let _ = scootie_bus::LocalToken { _private: () };
/// ```
///
/// ```compile_fail
/// // No `Default`: absence is part of the seal.
/// let _ = <scootie_bus::LocalToken as Default>::default();
/// ```
///
/// ```compile_fail
/// // No `Clone`: a token cannot be duplicated.
/// fn duplicate(t: scootie_bus::LocalToken) -> scootie_bus::LocalToken { t.clone() }
/// ```
pub struct LocalToken {
    _private: (),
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

/// Wire name of a state key, from the generated registry const — the registry
/// is the single source of truth, so this never drifts from the schema.
pub fn state_key_wire(key: state_keys_capnp::StateKey) -> String {
    let reg = state_keys_capnp::REGISTRY.get().expect("registry const");
    for d in reg.iter() {
        if d.get_key().expect("key") == key {
            return d
                .get_wire()
                .expect("wire")
                .to_str()
                .expect("utf8")
                .to_string();
        }
    }
    format!("{key:?}")
}

/// Resolve a wire key name (e.g. `battery:0`) to its typed handle, or `None` if
/// it is not in the registry.
pub fn state_key_from_wire(wire: &str) -> Option<state_keys_capnp::StateKey> {
    let reg = state_keys_capnp::REGISTRY.get().expect("registry const");
    for d in reg.iter() {
        if d.get_wire().expect("wire").to_str().expect("utf8") == wire {
            return Some(d.get_key().expect("key"));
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
/// flag with no value is the unknown-argument error carrying that token.
fn parse_args(args: &[String]) -> Result<BrokerArgs, String> {
    let mut parsed = BrokerArgs {
        socket: PathBuf::from(DEFAULT_SOCKET),
        settings_file: PathBuf::from(DEFAULT_SETTINGS_FILE),
        bridge_listen: None,
        bridge_connect: None,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" => match socket_arg(&args[i..]) {
                Some(path) => {
                    parsed.socket = PathBuf::from(path);
                    i += 2;
                }
                None => return Err("--socket".to_string()),
            },
            "--settings-file" if i + 1 < args.len() => {
                parsed.settings_file = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            "--bridge-listen" if i + 1 < args.len() => {
                parsed.bridge_listen = Some(args[i + 1].clone());
                i += 2;
            }
            "--bridge-connect" if i + 1 < args.len() => {
                parsed.bridge_connect = Some(args[i + 1].clone());
                i += 2;
            }
            other => return Err(other.to_string()),
        }
    }
    Ok(parsed)
}

/// Run the `broker` applet. `args` is the full argv, `args[0]` being the applet
/// name; logging is already initialised by the caller.
pub fn applet_main(args: Vec<String>) -> i32 {
    if matches!(args.get(1).map(String::as_str), Some("-h" | "--help")) {
        println!("{USAGE}");
        return 0;
    }
    let args: Vec<String> = args.into_iter().skip(1).collect();
    let BrokerArgs {
        socket,
        settings_file,
        bridge_listen,
        bridge_connect,
    } = match parse_args(&args) {
        Ok(parsed) => parsed,
        Err(other) => {
            eprintln!("scootie-broker: unknown argument {other:?}");
            eprintln!("{USAGE}");
            exit(2);
        }
    };

    if bridge_listen.is_some() && bridge_connect.is_some() {
        log::error!(target: "scootie_broker", "scootie-broker: FATAL: --bridge-listen and --bridge-connect are different roles");
        exit(2);
    }

    // Bridge role: serve the local UDS, relay to the peer over TCP (no local
    // state — the peer broker is authoritative).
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
        if let Err(e) = bridge::serve_bridge(&peer, listener) {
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
    if let Some(addr) = bridge_listen {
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
        let b = broker.clone();
        std::thread::spawn(move || {
            if let Err(e) = broker::serve_tcp(b, listener) {
                log::error!(target: "scootie_broker", "scootie-broker: bridge listener: {e}");
            }
        });
    }

    let listener = match broker::bind(&socket) {
        Ok(l) => l,
        Err(e) => {
            log::error!(target: "scootie_broker", "scootie-broker: FATAL: bind {}: {e}", socket.display());
            exit(1);
        }
    };
    log::info!(target: "scootie_broker", "scootie-broker: listening on {}", socket.display());
    if let Err(e) = broker::serve(broker, listener) {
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
