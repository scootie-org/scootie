//! Bus abstraction for `scootie-vehicle`, backed in production by a synchronous
//! command/publish [`Client`] paired with a push-based [`StateMirror`] that
//! serves all watched state hashes and sets directly from memory.

use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::{BusError, Client};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{LocalToken, Origin, StateMirror};

use crate::consts::SET_POWER_INHIBITS;
use crate::trip;

/// Every state key watched by [`crate::Service`] and the folded [`trip::Trip`]
/// counter. [`LiveBus`] subscribes to all of these via [`StateMirror`] so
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

/// Production bus client pairing a synchronous [`Client`] for writes/queues
/// with a push-based [`StateMirror`] for zero-round-trip in-memory state and
/// set reads.
pub struct LiveBus {
    client: Client,
    // Declared before `wake_read` so `StateMirror::drop` stops and joins its
    // thread (dropping the wake callback and write fd) before the read end
    // closes.
    mirror: StateMirror,
    wake_read: Option<OwnedFd>,
}

impl LiveBus {
    /// Connect to the broker Unix socket at `socket`, start the push-based
    /// [`StateMirror`] subscribed to every watched vehicle/trip key and set,
    /// and wait for the initial snapshot seed.
    pub fn connect(socket: &Path) -> std::io::Result<Self> {
        let client = Client::connect(socket)?;
        let (wake_read, wake_write) = create_wake_pipe();

        let mut builder = StateMirror::builder();
        for &key in MIRRORED_STATE_KEYS {
            builder = builder.state_all(key);
        }
        for &set in MIRRORED_SETS {
            builder = builder.set(set);
        }
        if let Some(write_fd) = wake_write {
            let write_fd = Arc::new(write_fd);
            builder = builder.wake(move || {
                let byte = [1u8];
                // SAFETY: `write_fd` is a valid non-blocking pipe owned by this
                // Arc for the entire lifetime of the mirror thread.
                let _ = unsafe { libc::write(write_fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
            });
        }

        let stop = Arc::new(AtomicBool::new(false));
        let mirror = builder.start(socket, stop);
        mirror.wait_change(0, INITIAL_SEED_TIMEOUT);

        Ok(Self {
            client,
            mirror,
            wake_read,
        })
    }

    /// Current change generation reported by the underlying [`StateMirror`].
    pub fn generation(&self) -> u64 {
        self.mirror.generation()
    }

    /// Whether the background [`StateMirror`] currently holds a seeded session.
    pub fn is_mirror_connected(&self) -> bool {
        self.mirror.is_connected()
    }

    /// Wait until the mirror generation differs from `since_gen` or `timeout`
    /// elapses.
    pub fn wait_change(&self, since_gen: u64, timeout: Duration) -> u64 {
        self.mirror.wait_change(since_gen, timeout)
    }

    /// File descriptor that becomes readable whenever the [`StateMirror`]
    /// receives a state or set update, allowing `poll(2)` loops to wake early.
    pub fn wake_fd(&self) -> Option<libc::c_int> {
        self.wake_read.as_ref().map(AsRawFd::as_raw_fd)
    }

    /// Drain pending wake bytes after `poll(2)` reports [`LiveBus::wake_fd`]
    /// readable.
    pub fn drain_wake(&self) {
        let Some(fd) = self.wake_fd() else {
            return;
        };
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: `fd` is a valid non-blocking pipe read descriptor.
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Bus for LiveBus {
    fn status(&mut self) -> Result<(bool, u32), BusError> {
        self.client.status()
    }

    fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError> {
        if MIRRORED_STATE_KEYS.contains(&key) && self.mirror.is_connected() {
            return Ok(mirror_hash(self.mirror.get_state(key)));
        }
        self.client.state_get(key)
    }

    fn state_get_fresh(&mut self, key: StateKey) -> Result<Hash, BusError> {
        self.client.state_get(key)
    }

    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, BusError> {
        self.client.state_push(key, fields)
    }

    fn state_expire(&mut self, key: StateKey, ttl_ms: u64) -> Result<(), BusError> {
        self.client.state_expire(key, ttl_ms)
    }

    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError> {
        self.client.queue_send(queue, payload)
    }

    fn queue_receive(
        &mut self,
        queue: &str,
        deadline_ms: u64,
    ) -> Result<Option<Vec<u8>>, BusError> {
        self.client.queue_receive(queue, deadline_ms)
    }

    fn queue_receive_tagged(
        &mut self,
        queue: &str,
        deadline_ms: u64,
    ) -> Result<Option<(Origin, Vec<u8>)>, BusError> {
        self.client.queue_receive_tagged(queue, deadline_ms)
    }

    fn topic_publish(
        &mut self,
        topic: &str,
        payload: &[u8],
        max_len: u32,
    ) -> Result<u64, BusError> {
        self.client.topic_publish(topic, payload, max_len)
    }

    fn set_add(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
        self.client.set_add(set, member)
    }

    fn set_remove(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
        self.client.set_remove(set, member)
    }

    fn set_all(&mut self, set: &str) -> Result<Vec<String>, BusError> {
        if MIRRORED_SETS.contains(&set) && self.mirror.is_connected() {
            return Ok(self.mirror.get_set(set).into_iter().collect());
        }
        self.client.set_all(set)
    }

    fn fault_raise(&mut self, group: &str, code: &str, desc: &str) -> Result<bool, BusError> {
        self.client.fault_raise(group, code, desc)
    }

    fn fault_clear(&mut self, group: &str, code: &str) -> Result<bool, BusError> {
        self.client.fault_clear(group, code)
    }

    fn local_token(&self) -> LocalToken {
        self.client.local_token()
    }

    fn take_dirty_states(&mut self) -> Option<BTreeSet<StateKey>> {
        if self.mirror.is_connected() {
            let (states, _sets) = self.mirror.take_dirty();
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

fn mirror_hash(fields: BTreeMap<String, String>) -> Hash {
    fields.into_iter().map(|(k, v)| (k, Val::Text(v))).collect()
}

fn create_wake_pipe() -> (Option<OwnedFd>, Option<OwnedFd>) {
    let mut fds = [-1 as libc::c_int; 2];
    // SAFETY: `pipe2` initializes both descriptors on success.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return (None, None);
    }
    // SAFETY: both descriptors were freshly created by `pipe2` and are owned
    // exclusively here.
    unsafe {
        (
            Some(OwnedFd::from_raw_fd(fds[0])),
            Some(OwnedFd::from_raw_fd(fds[1])),
        )
    }
}
