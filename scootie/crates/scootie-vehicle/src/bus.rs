//! Bus abstraction for `scootie-vehicle`, backed in production by a
//! [`MirroredClient`] paired with a [`WakePipe`] that serves all watched state
//! hashes, sets, and queue readiness notifications directly from memory.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::{BusError, Invoke};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{
    BrokerStatus, DisconnectPolicy, FaultBus, MirrorMeta, MirroredClient, Origin, QueueBus, RpcBus,
    SetBus, StateBus, StateMirror, StatusBus, StopHandle, TaggedMessage, TopicBus, WakePipe,
};

use crate::consts::{COMMAND_QUEUES, SET_POWER_INHIBITS};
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

/// The bus interface consumed by [`crate::Service`], composed from the shared
/// `scootie-bus` capability traits (automatically covering both [`LiveBus`]
/// and raw [`scootie_bus::client::Client`]).
pub trait Bus:
    StateBus + QueueBus + SetBus + TopicBus + FaultBus + StatusBus + RpcBus + MirrorMeta
{
}

impl<T> Bus for T where
    T: StateBus + QueueBus + SetBus + TopicBus + FaultBus + StatusBus + RpcBus + MirrorMeta
{
}

/// Production bus client pairing a [`MirroredClient`] for zero-round-trip
/// in-memory state/set/queue-readiness reads with a [`WakePipe`] for `poll(2)`
/// wakeups.
pub struct LiveBus {
    // Declared before `wake` so `MirroredClient` drops (stopping and joining
    // its mirror thread and dropping the wake callback) before `WakePipe`
    // closes its read end.
    inner: MirroredClient,
    wake: WakePipe,
}

impl LiveBus {
    /// Connect to the broker Unix socket at `socket`, start the push-based
    /// [`MirroredClient`] subscribed to every watched vehicle/trip key, set,
    /// and command queue, and wait for the initial snapshot seed.
    pub fn connect(socket: &Path) -> Result<Self, BusError> {
        let stop = StopHandle::new().map_err(BusError::from_io)?;
        Self::connect_with_stop(socket, stop)
    }

    /// Connect like [`LiveBus::connect`], sharing an external [`StopHandle`] so
    /// process shutdown wakes the mirror thread immediately.
    pub fn connect_with_stop(socket: &Path, stop: StopHandle) -> Result<Self, BusError> {
        let wake = WakePipe::new().map_err(BusError::from_io)?;
        let mut spec = StateMirror::builder();
        for &key in MIRRORED_STATE_KEYS {
            spec = spec.state_all(key);
        }
        for &set in MIRRORED_SETS {
            spec = spec.set(set);
        }
        for &queue in COMMAND_QUEUES {
            spec = spec.queue(queue);
        }
        spec = spec.queue(trip::Q_TRIP);
        let inner = MirroredClient::builder(spec.build())
            .disconnect_policy(DisconnectPolicy::FallbackToClient)
            .seed_timeout(INITIAL_SEED_TIMEOUT)
            .stop(stop)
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
    /// receives a state, set, or queue-readiness update, allowing `poll(2)`
    /// loops to wake early.
    pub fn wake_fd(&self) -> Option<libc::c_int> {
        Some(self.wake.raw_fd())
    }

    /// Raw file descriptor of the foreground command socket, allowing `poll(2)`
    /// to wake immediately when the broker routes an `rpcInvoke` frame.
    pub fn cmd_raw_fd(&self) -> Option<libc::c_int> {
        self.inner.cmd_raw_fd()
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

impl StateBus for LiveBus {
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

    fn get_field(&mut self, key: StateKey, field: &str) -> Result<Option<String>, BusError> {
        self.inner.get_field(key, field)
    }
}

impl QueueBus for LiveBus {
    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError> {
        self.inner.queue_send(queue, payload)
    }

    fn queue_send_tagged(
        &mut self,
        queue: &str,
        origin: Origin,
        payload: &[u8],
    ) -> Result<(), BusError> {
        self.inner.queue_send_tagged(queue, origin, payload)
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
    ) -> Result<Option<TaggedMessage>, BusError> {
        self.inner.queue_receive_tagged(queue, deadline_ms)
    }

    fn queue_try_receive(&mut self, queue: &str) -> Result<Option<Vec<u8>>, BusError> {
        self.inner.queue_try_receive(queue)
    }

    fn queue_try_receive_tagged(&mut self, queue: &str) -> Result<Option<TaggedMessage>, BusError> {
        self.inner.queue_try_receive_tagged(queue)
    }
}

impl SetBus for LiveBus {
    fn set_add(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
        self.inner.set_add(set, member)
    }

    fn set_remove(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
        self.inner.set_remove(set, member)
    }

    fn set_has(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
        self.inner.set_has(set, member)
    }

    fn set_all(&mut self, set: &str) -> Result<Vec<String>, BusError> {
        self.inner.set_all(set)
    }
}

impl TopicBus for LiveBus {
    fn topic_publish(
        &mut self,
        topic: &str,
        payload: &[u8],
        max_len: u32,
    ) -> Result<u64, BusError> {
        self.inner.topic_publish(topic, payload, max_len)
    }
}

impl FaultBus for LiveBus {
    fn fault_raise(&mut self, group: &str, code: &str) -> Result<bool, BusError> {
        self.inner.fault_raise(group, code)
    }

    fn fault_clear(&mut self, group: &str, code: &str) -> Result<bool, BusError> {
        self.inner.fault_clear(group, code)
    }
}

impl StatusBus for LiveBus {
    fn status(&mut self) -> Result<BrokerStatus, BusError> {
        self.inner.status()
    }
}

impl RpcBus for LiveBus {
    fn rpc_call(
        &mut self,
        method: &str,
        payload: &[u8],
        deadline_ms: u64,
    ) -> Result<Vec<u8>, BusError> {
        self.inner.rpc_call(method, payload, deadline_ms)
    }

    fn rpc_register(&mut self, method: &str) -> Result<(), BusError> {
        self.inner.rpc_register(method)
    }

    fn next_invoke(&mut self) -> Result<Invoke, BusError> {
        self.inner.next_invoke()
    }

    fn try_next_invoke(&mut self) -> Result<Option<Invoke>, BusError> {
        self.inner.try_next_invoke()
    }

    fn rpc_reply(&mut self, call_id: u64, payload: &[u8], error: &str) -> Result<(), BusError> {
        self.inner.rpc_reply(call_id, payload, error)
    }
}

impl MirrorMeta for LiveBus {
    fn take_dirty_states(&mut self) -> Option<BTreeSet<StateKey>> {
        MirrorMeta::take_dirty_states(&mut self.inner)
    }

    fn take_dirty_sets(&mut self) -> Option<BTreeSet<String>> {
        MirrorMeta::take_dirty_sets(&mut self.inner)
    }

    fn take_dirty_queues(&mut self) -> Option<BTreeSet<String>> {
        MirrorMeta::take_dirty_queues(&mut self.inner)
    }

    fn mirror_generation(&self) -> u64 {
        MirrorMeta::mirror_generation(&self.inner)
    }
}

/// Zero-cost adapter exposing any `&mut dyn Bus` as a [`trip::Bus`].
pub(crate) struct TripBus<'a, 'b>(pub &'a mut (dyn Bus + 'b));

impl StateBus for TripBus<'_, '_> {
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
}

impl QueueBus for TripBus<'_, '_> {
    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError> {
        self.0.queue_send(queue, payload)
    }

    fn queue_receive(
        &mut self,
        queue: &str,
        deadline_ms: u64,
    ) -> Result<Option<Vec<u8>>, BusError> {
        self.0.queue_receive(queue, deadline_ms)
    }

    fn queue_try_receive(&mut self, queue: &str) -> Result<Option<Vec<u8>>, BusError> {
        self.0.queue_try_receive(queue)
    }
}

impl MirrorMeta for TripBus<'_, '_> {
    fn take_dirty_states(&mut self) -> Option<BTreeSet<StateKey>> {
        self.0.take_dirty_states()
    }

    fn take_dirty_sets(&mut self) -> Option<BTreeSet<String>> {
        self.0.take_dirty_sets()
    }

    fn take_dirty_queues(&mut self) -> Option<BTreeSet<String>> {
        self.0.take_dirty_queues()
    }

    fn mirror_generation(&self) -> u64 {
        self.0.mirror_generation()
    }
}
