//! The state keys, fault sets, queues, and bus abstraction the dashboard uses.
//!
//! In production (`applet.rs`), [`LiveBus`] pairs a [`Client`] for writes/RPCs
//! with a push-based [`StateMirror`] subscribed to all 20 watched [`StateKey`]s
//! and all 3 active-fault sets. Watched reads (`state_get`, `set_all`, and
//! `backlight::Bus::get`) are served directly from `StateMirror` in memory with
//! zero broker polling round-trips per `pump()`.
//!
//! Unit and integration tests may pass `&mut Client` (which implements
//! [`UiBus`] directly without a mirror) or a custom [`UiBus`] implementation.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::Client;
use scootie_bus::mirror::{MirrorSpec, WakeCallback};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{BusError, StateMirror};

use crate::consts::{FAULT_BATTERY0, FAULT_BATTERY1, FAULT_ENGINE_ECU};

/// The hop-on command queue (`scooter:hop-on`): `engage`, `engage-learning`,
/// `release`, drained by `scootie-vehicle`.
pub const Q_HOP_ON: &str = "scooter:hop-on";

/// All 20 broker state hashes read by `Service::pump` (and `backlight::Service`).
pub const WATCHED_STATE_KEYS: [StateKey; 20] = [
    StateKey::Dashboard,
    StateKey::Vehicle,
    StateKey::EngineEcu,
    StateKey::Battery0,
    StateKey::Battery1,
    StateKey::AuxBattery,
    StateKey::CbBattery,
    StateKey::Scooter,
    StateKey::Navigation,
    StateKey::Gps,
    StateKey::Ble,
    StateKey::Internet,
    StateKey::Modem,
    StateKey::VersionMdb,
    StateKey::VersionDbc,
    StateKey::System,
    StateKey::Ota,
    StateKey::Keycard,
    StateKey::Trip,
    StateKey::Settings,
];

/// All 3 active-fault broker sets read by `Service::pump`.
pub const WATCHED_FAULT_SETS: [&str; 3] = [FAULT_ENGINE_ECU, FAULT_BATTERY0, FAULT_BATTERY1];

/// Whether `key` is mirrored in-memory by [`LiveBus`].
pub fn is_watched_state_key(key: StateKey) -> bool {
    WATCHED_STATE_KEYS.contains(&key)
}

/// Whether `set` is mirrored in-memory by [`LiveBus`].
pub fn is_watched_fault_set(set: &str) -> bool {
    WATCHED_FAULT_SETS.contains(&set)
}

/// Build the [`MirrorSpec`] covering all 20 watched [`StateKey`]s and 3 fault sets.
pub fn mirror_spec(wake: Option<WakeCallback>) -> MirrorSpec {
    let mut builder = StateMirror::builder();
    for key in WATCHED_STATE_KEYS {
        builder = builder.state_all(key);
    }
    for set in WATCHED_FAULT_SETS {
        builder = builder.set(set);
    }
    if let Some(cb) = wake {
        builder = builder.wake_arc(cb);
    }
    builder.build()
}

/// Start a [`StateMirror`] subscribed to all 20 watched [`StateKey`]s and 3 fault sets.
pub fn start_mirror(
    socket: impl Into<PathBuf>,
    stop: Arc<AtomicBool>,
    wake: Option<WakeCallback>,
) -> StateMirror {
    StateMirror::start(socket, mirror_spec(wake), stop)
}

/// Bus operations required by [`crate::service::Service`].
///
/// Implemented directly for [`Client`] (for synchronous tests and harness
/// scenarios) and for [`LiveBus`] (which serves watched reads from a
/// push-based [`StateMirror`] in memory).
pub trait UiBus {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError>;
    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, BusError>;
    fn set_all(&mut self, set: &str) -> Result<Vec<String>, BusError>;
    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError>;
    fn topic_subscribe(&mut self, topic: &str, from_seq: u64) -> Result<(), BusError>;
    fn rpc_call(
        &mut self,
        method: &str,
        payload: &[u8],
        deadline_ms: u64,
    ) -> Result<Vec<u8>, BusError>;

    /// Drain dirty state keys and set names changed since the last drain.
    ///
    /// Returns `None` when the bus has no push mirror (e.g. a bare [`Client`]),
    /// telling [`crate::service::Service::pump`] to poll all watched keys/sets.
    fn take_dirty(&mut self) -> Option<(BTreeSet<StateKey>, BTreeSet<String>)> {
        None
    }

    /// Current change generation counter when backed by a [`StateMirror`].
    fn mirror_generation(&self) -> Option<u64> {
        None
    }
}

impl UiBus for Client {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError> {
        Client::state_get(self, key)
    }

    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, BusError> {
        Client::state_push(self, key, fields)
    }

    fn set_all(&mut self, set: &str) -> Result<Vec<String>, BusError> {
        Client::set_all(self, set)
    }

    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError> {
        Client::queue_send(self, queue, payload)
    }

    fn topic_subscribe(&mut self, topic: &str, from_seq: u64) -> Result<(), BusError> {
        Client::topic_subscribe(self, topic, from_seq)
    }

    fn rpc_call(
        &mut self,
        method: &str,
        payload: &[u8],
        deadline_ms: u64,
    ) -> Result<Vec<u8>, BusError> {
        Client::rpc_call(self, method, payload, deadline_ms)
    }
}

/// Production dashboard bus: serves all 20 watched [`StateKey`]s and 3 fault
/// sets directly from an in-memory [`StateMirror`] (zero broker polling
/// round-trips per `pump()`), while forwarding writes, queues, and RPCs over
/// the underlying [`Client`].
pub struct LiveBus {
    client: Client,
    mirror: Arc<StateMirror>,
}

impl LiveBus {
    pub fn new(client: Client, mirror: Arc<StateMirror>) -> Self {
        Self { client, mirror }
    }

    pub fn mirror(&self) -> &Arc<StateMirror> {
        &self.mirror
    }

    pub fn client_mut(&mut self) -> &mut Client {
        &mut self.client
    }
}

impl UiBus for LiveBus {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError> {
        if is_watched_state_key(key) {
            let fields = self.mirror.get_state(key);
            Ok(fields.into_iter().map(|(k, v)| (k, Val::Text(v))).collect())
        } else {
            self.client.state_get(key)
        }
    }

    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, BusError> {
        self.client.state_push(key, fields)
    }

    fn set_all(&mut self, set: &str) -> Result<Vec<String>, BusError> {
        if is_watched_fault_set(set) {
            Ok(self.mirror.get_set(set).into_iter().collect())
        } else {
            self.client.set_all(set)
        }
    }

    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError> {
        self.client.queue_send(queue, payload)
    }

    fn topic_subscribe(&mut self, topic: &str, from_seq: u64) -> Result<(), BusError> {
        self.client.topic_subscribe(topic, from_seq)
    }

    fn rpc_call(
        &mut self,
        method: &str,
        payload: &[u8],
        deadline_ms: u64,
    ) -> Result<Vec<u8>, BusError> {
        self.client.rpc_call(method, payload, deadline_ms)
    }

    fn take_dirty(&mut self) -> Option<(BTreeSet<StateKey>, BTreeSet<String>)> {
        Some(self.mirror.take_dirty())
    }

    fn mirror_generation(&self) -> Option<u64> {
        Some(self.mirror.generation())
    }
}

impl crate::backlight::Bus for LiveBus {
    fn get(&mut self, key: StateKey, field: &str) -> Result<Option<String>, String> {
        if is_watched_state_key(key) {
            Ok(self.mirror.get_field(key, field))
        } else {
            let hash = self.client.state_get(key)?;
            Ok(hash.get(field).map(|v| v.to_string()))
        }
    }

    fn set(&mut self, key: StateKey, field: &str, value: &str) -> Result<(), String> {
        self.client
            .state_push(key, &[(field.to_string(), Val::Text(value.to_string()))])
            .map(|_| ())
            .map_err(Into::into)
    }
}
