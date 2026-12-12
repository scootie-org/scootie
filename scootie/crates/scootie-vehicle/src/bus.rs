//! Bus abstraction for `scootie-vehicle`, backed in production by a
//! [`MirroredClient`] paired with a [`WakePipe`] that serves all watched state
//! hashes and sets directly from memory.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::{BusError, Client};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{DisconnectPolicy, LocalToken, MirroredClient, Origin, StateMirror, WakePipe};

use crate::consts::SET_POWER_INHIBITS;
use crate::trip;

/// Every state key watched by [`crate::Service`] and the folded [`trip::Trip`]
/// counter. [`LiveBus`] subscribes to all of these via [`MirroredClient`] so
/// per-tick reads incur zero broker round-trips.
pub const MIRRORED_STATE_KEYS: &[StateKey] = &[
    StateKey::Vehicle,
    StateKey::EngineEcu,
    StateKey::Dashboard,
    StateKey::PowerManager,
    StateKey::Ble,
    StateKey::Keycard,
    StateKey::System,
    StateKey::Settings,
    StateKey::Ota,
    StateKey::Battery0,
    StateKey::Battery1,
];

/// Every broker set watched by [`crate::Service`].
pub const MIRRORED_SETS: &[&str] = &[SET_POWER_INHIBITS];

/// Initial snapshot wait when connecting [`LiveBus`].
const INITIAL_SEED_TIMEOUT: Duration = Duration::from_secs(2);

/// The bus interface consumed by [`crate::Service`].
///
/// Implemented both for [`LiveBus`] (production: push-based [`StateMirror`]
/// reads + synchronous writes/queues) and directly for [`Client`] (harness
/// scenarios and unit tests).
pub trait Bus {
    fn status(&mut self) -> Result<(bool, u32), BusError>;
    fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError>;

    /// Perform an uncached broker `state_get` when strict linearizability with
    /// an immediately preceding write is required (e.g., checking
    /// `power-manager.state` right after adding the actuator suspend inhibitor).
    fn state_get_fresh(&mut self, key: StateKey) -> Result<Hash, BusError> {
        self.state_get(key)
    }

    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, BusError>;
    fn state_expire(&mut self, key: StateKey, ttl_ms: u64) -> Result<(), BusError>;
    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError>;
    fn queue_receive(&mut self, queue: &str, deadline_ms: u64)
        -> Result<Option<Vec<u8>>, BusError>;
    fn queue_receive_tagged(
        &mut self,
        queue: &str,
        deadline_ms: u64,
    ) -> Result<Option<(Origin, Vec<u8>)>, BusError>;
    fn topic_publish(&mut self, topic: &str, payload: &[u8], max_len: u32)
        -> Result<u64, BusError>;
    fn set_add(&mut self, set: &str, member: &str) -> Result<bool, BusError>;
    fn set_remove(&mut self, set: &str, member: &str) -> Result<bool, BusError>;
    fn set_all(&mut self, set: &str) -> Result<Vec<String>, BusError>;
    fn fault_raise(&mut self, group: &str, code: &str, desc: &str) -> Result<bool, BusError>;
    fn fault_clear(&mut self, group: &str, code: &str) -> Result<bool, BusError>;
    fn local_token(&self) -> LocalToken;

    /// When backed by a push-based [`StateMirror`], returns the set of state
    /// keys that changed since the previous call (including every subscribed
    /// key on initial seed or reconnect). Returns `None` for direct polling
    /// clients so callers inspect every watched key.
    fn take_dirty_states(&mut self) -> Option<BTreeSet<StateKey>> {
        None
    }
}

impl Bus for Client {
    fn status(&mut self) -> Result<(bool, u32), BusError> {
        Client::status(self)
    }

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

    fn state_expire(&mut self, key: StateKey, ttl_ms: u64) -> Result<(), BusError> {
        Client::state_expire(self, key, ttl_ms)
    }

    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError> {
        Client::queue_send(self, queue, payload)
    }

    fn queue_receive(
        &mut self,
        queue: &str,
        deadline_ms: u64,
    ) -> Result<Option<Vec<u8>>, BusError> {
        Client::queue_receive(self, queue, deadline_ms)
    }

    fn queue_receive_tagged(
        &mut self,
        queue: &str,
        deadline_ms: u64,
    ) -> Result<Option<(Origin, Vec<u8>)>, BusError> {
        Client::queue_receive_tagged(self, queue, deadline_ms)
    }

    fn topic_publish(
        &mut self,
        topic: &str,
        payload: &[u8],
        max_len: u32,
    ) -> Result<u64, BusError> {
        Client::topic_publish(self, topic, payload, max_len)
    }

    fn set_add(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
        Client::set_add(self, set, member)
    }

    fn set_remove(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
        Client::set_remove(self, set, member)
    }

    fn set_all(&mut self, set: &str) -> Result<Vec<String>, BusError> {
        Client::set_all(self, set)
    }

    fn fault_raise(&mut self, group: &str, code: &str, desc: &str) -> Result<bool, BusError> {
        Client::fault_raise(self, group, code, desc)
    }

    fn fault_clear(&mut self, group: &str, code: &str) -> Result<bool, BusError> {
        Client::fault_clear(self, group, code)
    }

    fn local_token(&self) -> LocalToken {
        Client::local_token(self)
    }
}

/// Production bus client pairing a [`MirroredClient`] for zero-round-trip
/// in-memory state/set reads with a [`WakePipe`] for `poll(2)` wakeups.
pub struct LiveBus {
    // Declared before `wake` so `MirroredClient` drops (stopping and joining
    // its mirror thread and dropping the wake callback) before `WakePipe`
    // closes its read end.
    inner: MirroredClient,
    wake: WakePipe,
}

impl LiveBus {
    /// Connect to the broker Unix socket at `socket`, start the push-based
    /// [`MirroredClient`] subscribed to every watched vehicle/trip key and set,
    /// and wait for the initial snapshot seed.
    pub fn connect(socket: &Path) -> Result<Self, BusError> {
        let wake = WakePipe::new().map_err(BusError::from_io)?;
        let mut spec = StateMirror::builder();
        for &key in MIRRORED_STATE_KEYS {
            spec = spec.state_all(key);
        }
        for &set in MIRRORED_SETS {
            spec = spec.set(set);
        }
        let inner = MirroredClient::builder(spec.build())
            .disconnect_policy(DisconnectPolicy::FallbackToClient)
            .seed_timeout(INITIAL_SEED_TIMEOUT)
            .wake(wake.wake_callback())
            .connect(socket)?;

        Ok(Self { inner, wake })
    }

    /// Current change generation reported by the underlying [`StateMirror`].
    pub fn generation(&self) -> u64 {
        self.inner.generation()
    }

    /// Whether the background [`StateMirror`] currently holds a seeded session.
    pub fn is_mirror_connected(&self) -> bool {
        self.inner.is_mirror_connected()
    }

    /// Wait until the mirror generation differs from `since_gen` or `timeout`
    /// elapses.
    pub fn wait_change(&self, since_gen: u64, timeout: Duration) -> u64 {
        self.inner.wait_change(since_gen, timeout)
    }

    /// File descriptor that becomes readable whenever the [`StateMirror`]
    /// receives a state or set update, allowing `poll(2)` loops to wake early.
    pub fn wake_fd(&self) -> Option<libc::c_int> {
        Some(self.wake.raw_fd())
    }

    /// Drain pending wake bytes after `poll(2)` reports [`LiveBus::wake_fd`]
    /// readable.
    pub fn drain_wake(&self) {
        self.wake.drain();
    }

    /// Stop the background [`StateMirror`] thread.
    pub fn stop(&self) {
        self.inner.stop();
    }
}

impl Bus for LiveBus {
    fn status(&mut self) -> Result<(bool, u32), BusError> {
        self.inner.status()
    }

    fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError> {
        self.inner.state_get(key)
    }

    fn state_get_fresh(&mut self, key: StateKey) -> Result<Hash, BusError> {
        self.inner.state_get_fresh(key)
    }

    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, BusError> {
        self.inner.state_push(key, fields)
    }

    fn state_expire(&mut self, key: StateKey, ttl_ms: u64) -> Result<(), BusError> {
        self.inner.state_expire(key, ttl_ms)
    }

    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError> {
        self.inner.queue_send(queue, payload)
    }

    fn queue_receive(
        &mut self,
        queue: &str,
        deadline_ms: u64,
    ) -> Result<Option<Vec<u8>>, BusError> {
        self.inner.queue_receive(queue, deadline_ms)
    }

    fn queue_receive_tagged(
        &mut self,
        queue: &str,
        deadline_ms: u64,
    ) -> Result<Option<(Origin, Vec<u8>)>, BusError> {
        self.inner.queue_receive_tagged(queue, deadline_ms)
    }

    fn topic_publish(
        &mut self,
        topic: &str,
        payload: &[u8],
        max_len: u32,
    ) -> Result<u64, BusError> {
        self.inner.topic_publish(topic, payload, max_len)
    }

    fn set_add(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
        self.inner.set_add(set, member)
    }

    fn set_remove(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
        self.inner.set_remove(set, member)
    }

    fn set_all(&mut self, set: &str) -> Result<Vec<String>, BusError> {
        self.inner.set_all(set)
    }

    fn fault_raise(&mut self, group: &str, code: &str, desc: &str) -> Result<bool, BusError> {
        self.inner.fault_raise(group, code, desc)
    }

    fn fault_clear(&mut self, group: &str, code: &str) -> Result<bool, BusError> {
        self.inner.fault_clear(group, code)
    }

    fn local_token(&self) -> LocalToken {
        self.inner.local_token()
    }

    fn take_dirty_states(&mut self) -> Option<BTreeSet<StateKey>> {
        if self.inner.is_mirror_connected() {
            let (states, _sets) = self.inner.take_dirty();
            Some(states)
        } else {
            None
        }
    }
}

/// Zero-cost adapter exposing any `&mut dyn Bus` as a [`trip::Bus`].
pub(crate) struct TripBus<'a, 'b>(pub &'a mut (dyn Bus + 'b));

impl trip::Bus for TripBus<'_, '_> {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError> {
        self.0.state_get(key)
    }

    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, BusError> {
        self.0.state_push(key, fields)
    }

    fn state_expire(&mut self, key: StateKey, ttl_ms: u64) -> Result<(), BusError> {
        self.0.state_expire(key, ttl_ms)
    }

    fn queue_receive(
        &mut self,
        queue: &str,
        deadline_ms: u64,
    ) -> Result<Option<Vec<u8>>, BusError> {
        self.0.queue_receive(queue, deadline_ms)
    }
}
