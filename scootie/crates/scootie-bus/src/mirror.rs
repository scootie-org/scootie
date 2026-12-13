//! Push-based state, set, and queue-readiness mirror backed by a dedicated
//! broker subscription thread, plus [`MirroredClient`] and [`WakePipe`] for
//! zero-poll service integrations.
//!
//! Subscribes to the requested [`StateKey`]s (whole-hash or specific fields),
//! sets, and queues, atomically seeds initial snapshots + buffered deltas on
//! connect (and on every reconnect), and applies incremental
//! [`Notification::StateDelta`], [`Notification::SetChange`], and
//! [`Notification::QueueReady`] updates in memory without periodic polling.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::broker::{Hash, Val};
use crate::client::{
    BusError, Client, FieldGens, Inbound, Invoke, Notification, Op, TaggedMessage,
};
use crate::state_keys_capnp::StateKey;
pub use crate::sys::StopHandle;

/// Callback invoked whenever mirrored state, set membership, or queue
/// readiness changes.
pub type WakeCallback = Arc<dyn Fn() + Send + Sync>;

const RECONNECT_BACKOFF_START: Duration = Duration::from_millis(50);
const RECONNECT_BACKOFF_MAX: Duration = Duration::from_millis(500);
const SEED_IO_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_SEED_TIMEOUT: Duration = Duration::from_secs(2);

/// Non-blocking self-pipe whose write end is exposed as a [`WakeCallback`] for
/// [`StateMirror`] / [`MirroredClient`], and whose read end can be passed to
/// `poll(2)` / `epoll(2)` event loops.
///
/// Drop order note: drop any [`StateMirror`] or [`MirroredClient`] holding
/// callbacks from this pipe before dropping the [`WakePipe`] so its read end
/// stays open while the background mirror thread exits.
pub struct WakePipe {
    read_fd: OwnedFd,
    write_fd: Arc<OwnedFd>,
}

impl WakePipe {
    /// Create a new non-blocking, close-on-exec wake pipe via `pipe2(2)`.
    pub fn new() -> io::Result<Self> {
        let mut fds = [-1i32; 2];
        // SAFETY: `fds` is a valid 2-element array for pipe2(2).
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: pipe2 succeeded so both fds are freshly opened valid descriptors.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = Arc::new(unsafe { OwnedFd::from_raw_fd(fds[1]) });
        Ok(Self { read_fd, write_fd })
    }

    /// Build a [`WakeCallback`] that writes one non-blocking byte to the pipe.
    pub fn wake_callback(&self) -> WakeCallback {
        let write_fd = Arc::clone(&self.write_fd);
        Arc::new(move || {
            let byte = [1u8];
            // SAFETY: `write_fd` is a valid non-blocking pipe write descriptor
            // kept alive by `Arc<OwnedFd>` for the lifetime of the callback.
            let _ = unsafe { libc::write(write_fd.as_raw_fd(), byte.as_ptr().cast(), 1) };
        })
    }

    /// Raw file descriptor of the pipe's read end for `poll(2)` / `epoll(2)`.
    pub fn raw_fd(&self) -> RawFd {
        self.read_fd.as_raw_fd()
    }

    /// Drain all pending wake bytes after `poll(2)` reports [`WakePipe::raw_fd`]
    /// readable.
    pub fn drain(&self) {
        let fd = self.read_fd.as_raw_fd();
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

/// Specification of which state keys/fields, sets, and queues a
/// [`StateMirror`] tracks.
#[derive(Default, Clone)]
pub struct MirrorSpec {
    /// `(key, field)` pairs to subscribe to; an empty `field` (`""`) subscribes
    /// to every field of `key`.
    pub state_keys: Vec<(StateKey, String)>,
    /// Broker set names to subscribe to via `set_subscribe`.
    pub sets: Vec<String>,
    /// Broker queue names to subscribe to via `queue_subscribe`.
    pub queues: Vec<String>,
    /// Optional wake callback invoked (without holding internal locks) on every
    /// seed or incremental update.
    pub wake: Option<WakeCallback>,
}

impl std::fmt::Debug for MirrorSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MirrorSpec")
            .field("state_keys", &self.state_keys)
            .field("sets", &self.sets)
            .field("queues", &self.queues)
            .field("has_wake", &self.wake.is_some())
            .finish()
    }
}

impl MirrorSpec {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn queue(mut self, name: impl Into<String>) -> Self {
        self.queues.push(name.into());
        self
    }

    pub fn with_wake(mut self, wake: WakeCallback) -> Self {
        self.wake = Some(wake);
        self
    }
}

/// Fluent builder for [`MirrorSpec`].
#[derive(Default)]
pub struct MirrorBuilder {
    spec: MirrorSpec,
}

impl MirrorBuilder {
    /// Subscribe to a single `field` of `key` (or all fields when `field` is `""`).
    pub fn state(mut self, key: StateKey, field: impl Into<String>) -> Self {
        self.spec.state_keys.push((key, field.into()));
        self
    }

    /// Subscribe to every field of `key`.
    pub fn state_all(self, key: StateKey) -> Self {
        self.state(key, "")
    }

    /// Subscribe to set membership changes for `name`.
    pub fn set(mut self, name: impl Into<String>) -> Self {
        self.spec.sets.push(name.into());
        self
    }

    /// Subscribe to push queue-readiness notifications (`QueueReady`) for `name`.
    pub fn queue(mut self, name: impl Into<String>) -> Self {
        self.spec.queues.push(name.into());
        self
    }

    /// Register a wake callback invoked after each seed or delta update.
    pub fn wake(mut self, cb: impl Fn() + Send + Sync + 'static) -> Self {
        self.spec.wake = Some(Arc::new(cb));
        self
    }

    /// Register a shared wake callback invoked after each seed or delta update.
    pub fn wake_arc(mut self, cb: WakeCallback) -> Self {
        self.spec.wake = Some(cb);
        self
    }

    pub fn build(self) -> MirrorSpec {
        self.spec
    }

    /// Build the specification and immediately start the [`StateMirror`],
    /// returning an error if the background thread cannot be spawned.
    pub fn try_start(self, addr: impl Into<PathBuf>, stop: StopHandle) -> io::Result<StateMirror> {
        StateMirror::try_start(addr, self.spec, stop)
    }

    /// Build the specification and start the [`StateMirror`] (logs and returns
    /// an inactive mirror if thread creation fails, never panicking).
    pub fn start(self, addr: impl Into<PathBuf>, stop: StopHandle) -> StateMirror {
        StateMirror::start(addr, self.spec, stop)
    }
}

struct MirrorInner {
    states: BTreeMap<StateKey, Hash>,
    field_gens: BTreeMap<(StateKey, String), u64>,
    sets: BTreeMap<String, BTreeSet<String>>,
    dirty_states: BTreeSet<StateKey>,
    dirty_sets: BTreeSet<String>,
    dirty_queues: BTreeSet<String>,
    generation: u64,
    wake_seq: u64,
    connected: bool,
}

struct Shared {
    inner: Mutex<MirrorInner>,
    cvar: Condvar,
    stop: StopHandle,
    filter: WatchFilter,
    wake: Option<WakeCallback>,
}

impl Shared {
    fn notify_change(&self) {
        if let Some(wake) = &self.wake {
            wake();
        }
        self.cvar.notify_all();
    }
}

/// Filter table compiled from `MirrorSpec`: `None` means every field of the
/// state key is mirrored, `Some(fields)` restricts mirroring to those fields.
struct WatchFilter {
    state_keys: BTreeMap<StateKey, Option<BTreeSet<String>>>,
    sets: BTreeSet<String>,
    queues: BTreeSet<String>,
}

impl WatchFilter {
    fn from_spec(spec: &MirrorSpec) -> Self {
        let mut state_keys: BTreeMap<StateKey, Option<BTreeSet<String>>> = BTreeMap::new();
        for (key, field) in &spec.state_keys {
            if field.is_empty() {
                state_keys.insert(*key, None);
            } else {
                state_keys
                    .entry(*key)
                    .and_modify(|entry| {
                        if let Some(set) = entry {
                            set.insert(field.clone());
                        }
                    })
                    .or_insert_with(|| {
                        let mut set = BTreeSet::new();
                        set.insert(field.clone());
                        Some(set)
                    });
            }
        }
        let sets = spec.sets.iter().cloned().collect();
        let queues = spec.queues.iter().cloned().collect();
        Self {
            state_keys,
            sets,
            queues,
        }
    }

    fn matches_field(&self, key: StateKey, field: &str) -> bool {
        match self.state_keys.get(&key) {
            None => false,
            Some(None) => true,
            Some(Some(fields)) => fields.contains(field),
        }
    }
}

/// Reusable push-based mirror of broker state hashes, sets, and queue readiness.
pub struct StateMirror {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl StateMirror {
    /// Create a [`MirrorBuilder`] for configuring state keys, sets, queues, and
    /// wake callback.
    pub fn builder() -> MirrorBuilder {
        MirrorBuilder::default()
    }

    /// Start a background subscriber thread connected to the broker Unix socket
    /// at `addr`, returning any OS thread-spawn failure cleanly.
    pub fn try_start(
        addr: impl Into<PathBuf>,
        spec: MirrorSpec,
        stop: StopHandle,
    ) -> io::Result<Self> {
        let path = addr.into();
        let wake = spec.wake.clone();
        let filter = WatchFilter::from_spec(&spec);
        let shared = Arc::new(Shared {
            inner: Mutex::new(MirrorInner {
                states: BTreeMap::new(),
                field_gens: BTreeMap::new(),
                sets: BTreeMap::new(),
                dirty_states: BTreeSet::new(),
                dirty_sets: BTreeSet::new(),
                dirty_queues: BTreeSet::new(),
                generation: 0,
                wake_seq: 0,
                connected: false,
            }),
            cvar: Condvar::new(),
            stop,
            filter,
            wake,
        });

        let thread_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("scootie-state-mirror".into())
            .spawn(move || run_loop(path, spec, thread_shared))?;

        Ok(Self {
            shared,
            thread: Mutex::new(Some(handle)),
        })
    }

    /// Start a background subscriber thread connected to `addr`. If spawning
    /// the OS thread fails, logs an error and returns a disconnected mirror
    /// rather than panicking.
    pub fn start(addr: impl Into<PathBuf>, spec: MirrorSpec, stop: StopHandle) -> Self {
        let wake = spec.wake.clone();
        let filter = WatchFilter::from_spec(&spec);
        match Self::try_start(addr, spec, stop.clone()) {
            Ok(mirror) => mirror,
            Err(e) => {
                log::error!("state-mirror: failed to spawn subscriber thread: {e}");
                Self {
                    shared: Arc::new(Shared {
                        inner: Mutex::new(MirrorInner {
                            states: BTreeMap::new(),
                            field_gens: BTreeMap::new(),
                            sets: BTreeMap::new(),
                            dirty_states: BTreeSet::new(),
                            dirty_sets: BTreeSet::new(),
                            dirty_queues: BTreeSet::new(),
                            generation: 0,
                            wake_seq: 0,
                            connected: false,
                        }),
                        cvar: Condvar::new(),
                        stop,
                        filter,
                        wake,
                    }),
                    thread: Mutex::new(None),
                }
            }
        }
    }

    /// Like [`StateMirror::start`], attaching an explicit wake callback.
    pub fn start_with_wake(
        addr: impl Into<PathBuf>,
        mut spec: MirrorSpec,
        stop: StopHandle,
        wake: WakeCallback,
    ) -> Self {
        spec.wake = Some(wake);
        Self::start(addr, spec, stop)
    }

    /// Current change counter; starts at `0` and increments on every seed and
    /// every matching state/set/queue notification.
    pub fn generation(&self) -> u64 {
        self.shared.inner.lock().generation
    }

    /// Whether the background subscriber currently holds a seeded broker session.
    pub fn is_connected(&self) -> bool {
        self.shared.inner.lock().connected
    }

    /// Block until the background subscriber completes its initial (or
    /// reconnected) seed, the mirror is stopped, or `timeout` elapses.
    /// Returns `true` if connected.
    pub fn wait_connected(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut inner = self.shared.inner.lock();
        while !inner.connected && !self.shared.stop.is_stopped() {
            if self
                .shared
                .cvar
                .wait_until(&mut inner, deadline)
                .timed_out()
            {
                break;
            }
        }
        inner.connected
    }

    /// Block until [`StateMirror::generation`] differs from `since_gen`,
    /// [`StateMirror::wake_waiters`] is called, the mirror is stopped, or
    /// `timeout` elapses. Returns the observed generation.
    pub fn wait_change(&self, since_gen: u64, timeout: Duration) -> u64 {
        let deadline = Instant::now() + timeout;
        let mut inner = self.shared.inner.lock();
        let start_wake = inner.wake_seq;
        while inner.generation == since_gen
            && inner.wake_seq == start_wake
            && !self.shared.stop.is_stopped()
        {
            if self
                .shared
                .cvar
                .wait_until(&mut inner, deadline)
                .timed_out()
            {
                break;
            }
        }
        inner.generation
    }

    /// Wake any threads blocked in [`StateMirror::wait_change`] (and invoke the
    /// wake callback, if configured) without mutating mirrored state or
    /// advancing [`StateMirror::generation`].
    pub fn wake_waiters(&self) {
        {
            let mut inner = self.shared.inner.lock();
            inner.wake_seq = inner.wake_seq.wrapping_add(1);
        }
        self.shared.notify_change();
    }

    fn wait_fields_synced(&self, key: StateKey, targets: &[(String, u64, Val)], timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut inner = self.shared.inner.lock();
        loop {
            if !inner.connected || self.shared.stop.is_stopped() {
                break;
            }
            let synced = targets.iter().all(|(name, before_gen, pushed_val)| {
                let cur_gen = inner
                    .field_gens
                    .get(&(key, name.clone()))
                    .copied()
                    .unwrap_or(0);
                if cur_gen > *before_gen {
                    return true;
                }
                let cur_val = inner.states.get(&key).and_then(|h| h.get(name));
                match pushed_val {
                    Val::Absent => cur_val.is_none(),
                    other => cur_val == Some(other),
                }
            });
            if synced {
                break;
            }
            if self
                .shared
                .cvar
                .wait_until(&mut inner, deadline)
                .timed_out()
            {
                break;
            }
        }
    }

    fn wait_set_member_synced(&self, set: &str, member: &str, present: bool, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut inner = self.shared.inner.lock();
        loop {
            if !inner.connected || self.shared.stop.is_stopped() {
                break;
            }
            let has = inner.sets.get(set).is_some_and(|s| s.contains(member));
            if has == present {
                break;
            }
            if self
                .shared
                .cvar
                .wait_until(&mut inner, deadline)
                .timed_out()
            {
                break;
            }
        }
    }

    /// Whether `key` is included in this mirror's subscription specification
    /// (whole-hash or field subset).
    pub fn watches_state(&self, key: StateKey) -> bool {
        self.shared.filter.state_keys.contains_key(&key)
    }

    /// Whether every field of `key` is mirrored (subscribed via `state_all`,
    /// not a field subset).
    pub fn watches_whole_state(&self, key: StateKey) -> bool {
        matches!(self.shared.filter.state_keys.get(&key), Some(None))
    }

    /// Whether `(key, field)` is included in this mirror's subscription
    /// specification.
    pub fn watches_field(&self, key: StateKey, field: &str) -> bool {
        self.shared.filter.matches_field(key, field)
    }

    /// Whether set `name` is included in this mirror's subscription
    /// specification.
    pub fn watches_set(&self, name: &str) -> bool {
        self.shared.filter.sets.contains(name)
    }

    /// Whether queue `name` is included in this mirror's subscription
    /// specification.
    pub fn watches_queue(&self, name: &str) -> bool {
        self.shared.filter.queues.contains(name)
    }

    pub fn watches_any_state(&self) -> bool {
        !self.shared.filter.state_keys.is_empty()
    }

    pub fn watches_any_set(&self) -> bool {
        !self.shared.filter.sets.is_empty()
    }

    pub fn watches_any_queue(&self) -> bool {
        !self.shared.filter.queues.is_empty()
    }

    /// Clone the mirrored fields for `key` rendered as strings.
    pub fn get_state(&self, key: StateKey) -> BTreeMap<String, String> {
        self.shared
            .inner
            .lock()
            .states
            .get(&key)
            .map(|fields| {
                fields
                    .iter()
                    .map(|(k, v)| (k.clone(), v.to_string()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Clone the mirrored fields for `key` as a typed broker [`Hash`].
    pub fn get_hash(&self, key: StateKey) -> Hash {
        self.shared
            .inner
            .lock()
            .states
            .get(&key)
            .cloned()
            .unwrap_or_default()
    }

    /// Read a single typed mirrored field value for `key`.
    pub fn get_val(&self, key: StateKey, field: &str) -> Option<Val> {
        self.shared
            .inner
            .lock()
            .states
            .get(&key)
            .and_then(|fields| fields.get(field))
            .cloned()
    }

    /// Read a single mirrored field value for `key` rendered as a string.
    pub fn get_field(&self, key: StateKey, field: &str) -> Option<String> {
        self.shared
            .inner
            .lock()
            .states
            .get(&key)
            .and_then(|fields| fields.get(field))
            .map(ToString::to_string)
    }

    /// Clone the mirrored members of set `name`.
    pub fn get_set(&self, name: &str) -> BTreeSet<String> {
        self.shared
            .inner
            .lock()
            .sets
            .get(name)
            .cloned()
            .unwrap_or_default()
    }

    /// Whether `member` is currently present in mirrored set `name`.
    pub fn has_set_member(&self, name: &str, member: &str) -> bool {
        self.shared
            .inner
            .lock()
            .sets
            .get(name)
            .is_some_and(|members| members.contains(member))
    }

    /// Drain and return the state keys and set names that changed since the
    /// previous call.
    pub fn take_dirty(&self) -> (BTreeSet<StateKey>, BTreeSet<String>) {
        let mut inner = self.shared.inner.lock();
        let dirty_states = std::mem::take(&mut inner.dirty_states);
        let dirty_sets = std::mem::take(&mut inner.dirty_sets);
        (dirty_states, dirty_sets)
    }

    /// Drain and return the state keys that changed since the previous call.
    pub fn take_dirty_states(&self) -> BTreeSet<StateKey> {
        std::mem::take(&mut self.shared.inner.lock().dirty_states)
    }

    /// Drain and return the set names that changed since the previous call.
    pub fn take_dirty_sets(&self) -> BTreeSet<String> {
        std::mem::take(&mut self.shared.inner.lock().dirty_sets)
    }

    /// Drain and return the subscribed queue names that became ready (either
    /// pre-populated before startup or receiving a `QueueSend`) since the
    /// previous call.
    pub fn take_dirty_queues(&self) -> BTreeSet<String> {
        std::mem::take(&mut self.shared.inner.lock().dirty_queues)
    }

    /// Signal the background subscriber thread to exit immediately and wait for
    /// it to join.
    pub fn stop(&self) {
        self.shared.stop.stop();
        {
            let _guard = self.shared.inner.lock();
        }
        self.shared.cvar.notify_all();
        if let Some(handle) = self.thread.lock().take() {
            let _ = handle.join();
        }
    }
}

impl Drop for StateMirror {
    fn drop(&mut self) {
        self.stop();
    }
}

/// How [`MirroredClient`] behaves on reads of watched keys/sets when the
/// background [`StateMirror`] is disconnected or has not yet completed seeding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisconnectPolicy {
    /// Return `Err(BusError::Disconnected(_))` when the mirror is disconnected.
    FailClosed,
    /// Fall back to a direct round-trip on the underlying [`Client`].
    FallbackToClient,
    /// Serve whatever snapshot the mirror currently caches in memory (falling
    /// back to the client if the initial seed has never completed).
    ServeCached,
}

/// Fluent builder for [`MirroredClient`].
pub struct MirroredClientBuilder {
    spec: MirrorSpec,
    policy: DisconnectPolicy,
    sync_own_writes: Option<Duration>,
    seed_timeout: Duration,
    stop: Option<StopHandle>,
}

impl MirroredClientBuilder {
    /// Set the read policy when the mirror is disconnected (default:
    /// [`DisconnectPolicy::FallbackToClient`]).
    pub fn disconnect_policy(mut self, policy: DisconnectPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Wait up to `timeout` after a [`MirroredClient::state_push`] on a watched
    /// key for the mirror to reflect the change before returning.
    pub fn sync_own_writes(mut self, timeout: Duration) -> Self {
        self.sync_own_writes = Some(timeout);
        self
    }

    /// How long [`MirroredClientBuilder::connect`] waits for the initial mirror
    /// snapshot seed (default: 2 seconds). Pass `Duration::ZERO` to return
    /// immediately without waiting.
    pub fn seed_timeout(mut self, timeout: Duration) -> Self {
        self.seed_timeout = timeout;
        self
    }

    /// Supply an external [`StopHandle`] shared with the background
    /// [`StateMirror`] so stopping it wakes `poll(2)` immediately.
    pub fn stop(mut self, stop: StopHandle) -> Self {
        self.stop = Some(stop);
        self
    }

    /// Register a wake callback invoked whenever mirrored state, sets, or
    /// queues change.
    pub fn wake(mut self, wake: WakeCallback) -> Self {
        self.spec.wake = Some(wake);
        self
    }

    /// Connect the command [`Client`], start the background [`StateMirror`],
    /// and wait up to `seed_timeout` for initial seeding.
    pub fn connect(self, socket: impl AsRef<Path>) -> Result<MirroredClient, BusError> {
        let socket = socket.as_ref();
        let client = Client::connect(socket).map_err(BusError::from_io)?;
        let stop = match self.stop {
            Some(s) => s,
            None => StopHandle::new().map_err(BusError::from_io)?,
        };
        let mirror = Arc::new(
            StateMirror::try_start(socket.to_path_buf(), self.spec, stop)
                .map_err(BusError::from_io)?,
        );
        if !self.seed_timeout.is_zero() {
            mirror.wait_connected(self.seed_timeout);
        }
        Ok(MirroredClient {
            client,
            mirror,
            policy: self.policy,
            sync_own_writes: self.sync_own_writes,
        })
    }
}

/// Unified bus client pairing a synchronous [`Client`] for writes/queues/RPCs
/// with a push-based [`StateMirror`] for zero-round-trip in-memory reads of
/// watched state keys, sets, and queue readiness.
pub struct MirroredClient {
    client: Client,
    mirror: Arc<StateMirror>,
    policy: DisconnectPolicy,
    sync_own_writes: Option<Duration>,
}

impl MirroredClient {
    /// Start configuring a new [`MirroredClient`] from a [`MirrorSpec`].
    pub fn builder(spec: MirrorSpec) -> MirroredClientBuilder {
        MirroredClientBuilder {
            spec,
            policy: DisconnectPolicy::FallbackToClient,
            sync_own_writes: None,
            seed_timeout: DEFAULT_SEED_TIMEOUT,
            stop: None,
        }
    }

    /// Assemble a [`MirroredClient`] from an already-connected [`Client`] and
    /// shared [`StateMirror`].
    pub fn from_parts(client: Client, mirror: Arc<StateMirror>, policy: DisconnectPolicy) -> Self {
        Self {
            client,
            mirror,
            policy,
            sync_own_writes: None,
        }
    }

    // --------------------------------------------------------- mirrored reads

    /// Read a state hash: served in memory from [`StateMirror`] ONLY when
    /// `key` is watched in full (`state_all`), respecting [`DisconnectPolicy`]
    /// if disconnected; field-subset or unwatched keys fall through to
    /// [`Client::state_get`].
    pub fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError> {
        if self.mirror.watches_whole_state(key) {
            if self.mirror.is_connected() {
                return Ok(self.mirror.get_hash(key));
            }
            return match self.policy {
                DisconnectPolicy::FailClosed => Err(BusError::Disconnected(
                    "state mirror not connected".to_string(),
                )),
                DisconnectPolicy::FallbackToClient => self.client.state_get(key),
                DisconnectPolicy::ServeCached => {
                    if self.mirror.generation() == 0 {
                        self.client.state_get(key)
                    } else {
                        Ok(self.mirror.get_hash(key))
                    }
                }
            };
        }
        self.client.state_get(key)
    }

    /// Bypass [`StateMirror`] and fetch the authoritative hash directly from
    /// the broker.
    pub fn state_get_fresh(&mut self, key: StateKey) -> Result<Hash, BusError> {
        self.client.state_get(key)
    }

    /// Read a single state field: served in memory from [`StateMirror`] when
    /// `(key, field)` is watched (respecting [`DisconnectPolicy`] if
    /// disconnected), otherwise fetched from the broker.
    pub fn get_field(&mut self, key: StateKey, field: &str) -> Result<Option<String>, BusError> {
        if self.mirror.watches_field(key, field) {
            if self.mirror.is_connected() {
                return Ok(self.mirror.get_field(key, field));
            }
            return match self.policy {
                DisconnectPolicy::FailClosed => Err(BusError::Disconnected(
                    "state mirror not connected".to_string(),
                )),
                DisconnectPolicy::FallbackToClient => Ok(self
                    .client
                    .state_get(key)?
                    .get(field)
                    .map(ToString::to_string)),
                DisconnectPolicy::ServeCached => {
                    if self.mirror.generation() == 0 {
                        Ok(self
                            .client
                            .state_get(key)?
                            .get(field)
                            .map(ToString::to_string))
                    } else {
                        Ok(self.mirror.get_field(key, field))
                    }
                }
            };
        }
        Ok(self
            .client
            .state_get(key)?
            .get(field)
            .map(ToString::to_string))
    }

    /// Read all members of set `set`: served in memory from [`StateMirror`]
    /// when `set` is watched (respecting [`DisconnectPolicy`] if disconnected),
    /// otherwise fetched from the broker.
    pub fn set_all(&mut self, set: &str) -> Result<Vec<String>, BusError> {
        if self.mirror.watches_set(set) {
            if self.mirror.is_connected() {
                return Ok(self.mirror.get_set(set).into_iter().collect());
            }
            return match self.policy {
                DisconnectPolicy::FailClosed => Err(BusError::Disconnected(
                    "state mirror not connected".to_string(),
                )),
                DisconnectPolicy::FallbackToClient => self.client.set_all(set),
                DisconnectPolicy::ServeCached => {
                    if self.mirror.generation() == 0 {
                        self.client.set_all(set)
                    } else {
                        Ok(self.mirror.get_set(set).into_iter().collect())
                    }
                }
            };
        }
        self.client.set_all(set)
    }

    /// Bypass [`StateMirror`] and fetch the authoritative set members directly
    /// from the broker.
    pub fn set_all_fresh(&mut self, set: &str) -> Result<Vec<String>, BusError> {
        self.client.set_all(set)
    }

    /// Check whether `member` belongs to `set`: served in memory from
    /// [`StateMirror`] when `set` is watched (respecting [`DisconnectPolicy`]
    /// if disconnected), otherwise fetched from the broker.
    pub fn set_has(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
        if self.mirror.watches_set(set) {
            if self.mirror.is_connected() {
                return Ok(self.mirror.has_set_member(set, member));
            }
            return match self.policy {
                DisconnectPolicy::FailClosed => Err(BusError::Disconnected(
                    "state mirror not connected".to_string(),
                )),
                DisconnectPolicy::FallbackToClient => self.client.set_has(set, member),
                DisconnectPolicy::ServeCached => {
                    if self.mirror.generation() == 0 {
                        self.client.set_has(set, member)
                    } else {
                        Ok(self.mirror.has_set_member(set, member))
                    }
                }
            };
        }
        self.client.set_has(set, member)
    }

    // ----------------------------------------------- writes & RPC pass-through

    pub fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, BusError> {
        let before_gens: Option<BTreeMap<String, (u64, Val)>> =
            if self.sync_own_writes.is_some() && self.mirror.watches_state(key) {
                let inner = self.mirror.shared.inner.lock();
                let mut snap = BTreeMap::new();
                for (name, val) in fields {
                    if self.mirror.watches_field(key, name) {
                        let gen = inner
                            .field_gens
                            .get(&(key, name.clone()))
                            .copied()
                            .unwrap_or(0);
                        snap.insert(name.clone(), (gen, val.clone()));
                    }
                }
                Some(snap)
            } else {
                None
            };
        let changed = self.client.state_push(key, fields)?;
        if let (Some(wait), Some(snap)) = (self.sync_own_writes, before_gens) {
            if !changed.is_empty() && self.mirror.is_connected() {
                let targets: Vec<(String, u64, Val)> = changed
                    .iter()
                    .filter_map(|name| {
                        snap.get(name)
                            .map(|(before_gen, val)| (name.clone(), *before_gen, val.clone()))
                    })
                    .collect();
                if !targets.is_empty() {
                    self.mirror.wait_fields_synced(key, &targets, wait);
                }
            }
        }
        Ok(changed)
    }

    pub fn status(&mut self) -> Result<(bool, u32), BusError> {
        self.client.status()
    }

    pub fn state_expire(&mut self, key: StateKey, ttl_ms: u64) -> Result<(), BusError> {
        self.client.state_expire(key, ttl_ms)
    }

    pub fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError> {
        self.client.queue_send(queue, payload)
    }

    pub fn queue_send_tagged(
        &mut self,
        queue: &str,
        origin: crate::Origin,
        payload: &[u8],
    ) -> Result<(), BusError> {
        self.client.queue_send_tagged(queue, origin, payload)
    }

    pub fn queue_subscribe(&mut self, queue: &str) -> Result<(), BusError> {
        self.client.queue_subscribe(queue)
    }

    pub fn queue_receive(
        &mut self,
        queue: &str,
        deadline_ms: u64,
    ) -> Result<Option<Vec<u8>>, BusError> {
        self.client.queue_receive(queue, deadline_ms)
    }

    pub fn queue_try_receive(&mut self, queue: &str) -> Result<Option<Vec<u8>>, BusError> {
        self.client.queue_try_receive(queue)
    }

    pub fn queue_receive_tagged(
        &mut self,
        queue: &str,
        deadline_ms: u64,
    ) -> Result<Option<TaggedMessage>, BusError> {
        self.client.queue_receive_tagged(queue, deadline_ms)
    }

    pub fn queue_try_receive_tagged(
        &mut self,
        queue: &str,
    ) -> Result<Option<TaggedMessage>, BusError> {
        self.client.queue_try_receive_tagged(queue)
    }

    pub fn topic_publish(
        &mut self,
        topic: &str,
        payload: &[u8],
        max_len: u32,
    ) -> Result<u64, BusError> {
        self.client.topic_publish(topic, payload, max_len)
    }

    pub fn topic_subscribe(&mut self, topic: &str, from_seq: u64) -> Result<(), BusError> {
        self.client.topic_subscribe(topic, from_seq)
    }

    pub fn next_notification(&mut self) -> Result<Notification, BusError> {
        self.client.next_notification()
    }

    pub fn next_notification_interruptible(
        &mut self,
        stop_fd: RawFd,
    ) -> Result<Option<Notification>, BusError> {
        self.client.next_notification_interruptible(stop_fd)
    }

    pub fn set_add(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
        let added = self.client.set_add(set, member)?;
        if added {
            if let Some(wait) = self.sync_own_writes {
                if self.mirror.watches_set(set) && self.mirror.is_connected() {
                    self.mirror.wait_set_member_synced(set, member, true, wait);
                }
            }
        }
        Ok(added)
    }

    pub fn set_remove(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
        let removed = self.client.set_remove(set, member)?;
        if removed {
            if let Some(wait) = self.sync_own_writes {
                if self.mirror.watches_set(set) && self.mirror.is_connected() {
                    self.mirror.wait_set_member_synced(set, member, false, wait);
                }
            }
        }
        Ok(removed)
    }

    pub fn fault_raise(&mut self, group: &str, code: &str) -> Result<bool, BusError> {
        self.client.fault_raise(group, code)
    }

    pub fn fault_clear(&mut self, group: &str, code: &str) -> Result<bool, BusError> {
        self.client.fault_clear(group, code)
    }

    pub fn transaction(&mut self, ops: &[Op]) -> Result<(), BusError> {
        self.client.transaction(ops)
    }

    pub fn rpc_register(&mut self, method: &str) -> Result<(), BusError> {
        self.client.rpc_register(method)
    }

    pub fn rpc_call(
        &mut self,
        method: &str,
        payload: &[u8],
        deadline_ms: u64,
    ) -> Result<Vec<u8>, BusError> {
        self.client.rpc_call(method, payload, deadline_ms)
    }

    pub fn rpc_reply(&mut self, call_id: u64, payload: &[u8], error: &str) -> Result<(), BusError> {
        self.client.rpc_reply(call_id, payload, error)
    }

    pub fn next_invoke(&mut self) -> Result<Invoke, BusError> {
        self.client.next_invoke()
    }

    pub fn try_next_invoke(&mut self) -> Result<Option<Invoke>, BusError> {
        self.client.try_next_invoke()
    }

    pub fn read(&mut self) -> Result<Inbound, BusError> {
        self.client.read()
    }

    pub fn seed_if_absent(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<(String, Val)>, BusError> {
        self.client.seed_if_absent(key, fields)
    }

    // ------------------------------------------------ mirror/client accessors

    pub fn mirror(&self) -> &StateMirror {
        &self.mirror
    }

    pub fn mirror_arc(&self) -> &Arc<StateMirror> {
        &self.mirror
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn client_mut(&mut self) -> &mut Client {
        &mut self.client
    }

    /// Raw file descriptor of the command [`Client`] socket (for `poll(2)` loops
    /// waiting on routed `rpcInvoke` frames alongside a [`WakePipe`]).
    pub fn cmd_raw_fd(&self) -> Option<RawFd> {
        self.client.raw_fd()
    }

    pub fn generation(&self) -> u64 {
        self.mirror.generation()
    }

    pub fn is_mirror_connected(&self) -> bool {
        self.mirror.is_connected()
    }

    pub fn wait_change(&self, since_gen: u64, timeout: Duration) -> u64 {
        self.mirror.wait_change(since_gen, timeout)
    }

    pub fn wake_waiters(&self) {
        self.mirror.wake_waiters();
    }

    pub fn take_dirty(&self) -> (BTreeSet<StateKey>, BTreeSet<String>) {
        self.mirror.take_dirty()
    }

    pub fn take_dirty_states(&self) -> BTreeSet<StateKey> {
        self.mirror.take_dirty_states()
    }

    pub fn take_dirty_sets(&self) -> BTreeSet<String> {
        self.mirror.take_dirty_sets()
    }

    pub fn take_dirty_queues(&self) -> BTreeSet<String> {
        self.mirror.take_dirty_queues()
    }

    pub fn stop(&self) {
        self.mirror.stop();
    }
}

fn run_loop(path: PathBuf, spec: MirrorSpec, shared: Arc<Shared>) {
    let mut backoff = RECONNECT_BACKOFF_START;

    'run: while !shared.stop.is_stopped() {
        let mut client = match Client::connect(&path) {
            Ok(c) => c,
            Err(e) => {
                log::debug!("state-mirror: connect {} failed: {e}", path.display());
                if shared.stop.wait_timeout(backoff) {
                    break;
                }
                backoff = (backoff * 2).min(RECONNECT_BACKOFF_MAX);
                continue;
            }
        };

        client.set_io_timeout(SEED_IO_TIMEOUT);

        if let Err(e) = subscribe_and_seed(&mut client, &spec, &shared) {
            log::warn!("state-mirror: subscribe/seed failed: {e}");
            shared.inner.lock().connected = false;
            if shared.stop.wait_timeout(backoff) {
                break;
            }
            backoff = (backoff * 2).min(RECONNECT_BACKOFF_MAX);
            continue;
        }

        backoff = RECONNECT_BACKOFF_START;

        while !shared.stop.is_stopped() {
            match client.next_notification_interruptible_with_gens(shared.stop.raw_fd()) {
                Ok(Some((n, gens))) => apply_notification(&shared, n, &gens),
                Ok(None) => break 'run,
                Err(err) => {
                    if !shared.stop.is_stopped() {
                        log::warn!("state-mirror: subscription lost: {err}");
                    }
                    shared.inner.lock().connected = false;
                    break;
                }
            }
        }
    }

    shared.inner.lock().connected = false;
    shared.cvar.notify_all();
}

/// Subscribe before reading snapshots, then drain any notifications that
/// arrived during seeding and apply snapshots + buffered deltas inside the same
/// lock acquisition before flipping `connected = true` and bumping `generation`.
fn subscribe_and_seed(
    client: &mut Client,
    spec: &MirrorSpec,
    shared: &Shared,
) -> Result<(), BusError> {
    let filter = &shared.filter;
    for (key, field) in &spec.state_keys {
        client.state_subscribe(*key, field)?;
    }
    for set in &filter.sets {
        client.set_subscribe(set)?;
    }
    for queue in &filter.queues {
        client.queue_subscribe(queue)?;
    }

    let mut seeded_states: BTreeMap<StateKey, (Hash, FieldGens)> = BTreeMap::new();
    for &key in filter.state_keys.keys() {
        let (hash, gens) = client.state_get_gen(key)?;
        let mut fields = Hash::new();
        let mut key_gens = FieldGens::new();
        for (name, val) in hash {
            if val != Val::Absent && filter.matches_field(key, &name) {
                if let Some(&gen) = gens.get(&name) {
                    if gen > 0 {
                        key_gens.insert(name.clone(), gen);
                    }
                }
                fields.insert(name, val);
            }
        }
        seeded_states.insert(key, (fields, key_gens));
    }

    let mut seeded_sets: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for set in &filter.sets {
        let members = client.set_all(set)?;
        seeded_sets.insert(set.clone(), members.into_iter().collect());
    }

    // Barrier when only queues are subscribed so any broker-emitted QueueReady
    // frames from `queue_subscribe` are already buffered before draining.
    if filter.state_keys.is_empty() && filter.sets.is_empty() && !filter.queues.is_empty() {
        let _ = client.status()?;
    }

    let mut buffered = Vec::new();
    while let Some(entry) = client.try_next_notification_with_gens()? {
        buffered.push(entry);
    }

    {
        let mut inner = shared.inner.lock();
        inner.field_gens.clear();
        for (key, (fields, key_gens)) in seeded_states {
            inner.states.insert(key, fields);
            for (name, gen) in key_gens {
                inner.field_gens.insert((key, name), gen);
            }
            inner.dirty_states.insert(key);
        }
        for (set, members) in seeded_sets {
            inner.sets.insert(set.clone(), members);
            inner.dirty_sets.insert(set);
        }
        for (n, gens) in buffered {
            apply_notification_locked(&mut inner, filter, n, &gens);
        }
        inner.connected = true;
        inner.generation = inner.generation.wrapping_add(1);
    }
    shared.notify_change();
    Ok(())
}

fn apply_notification(shared: &Shared, n: Notification, gens: &FieldGens) {
    let changed = {
        let mut inner = shared.inner.lock();
        let changed = apply_notification_locked(&mut inner, &shared.filter, n, gens);
        if changed {
            inner.generation = inner.generation.wrapping_add(1);
        }
        changed
    };
    if changed {
        shared.notify_change();
    }
}

fn apply_notification_locked(
    inner: &mut MirrorInner,
    filter: &WatchFilter,
    n: Notification,
    gens: &FieldGens,
) -> bool {
    match n {
        Notification::StateDelta { key, changed } => {
            let entry = inner.states.entry(key).or_default();
            let mut any = false;
            for (field, val) in changed {
                if !filter.matches_field(key, &field) {
                    continue;
                }
                let incoming_gen = gens.get(&field).copied().unwrap_or(0);
                if incoming_gen > 0 {
                    let current_gen = inner
                        .field_gens
                        .get(&(key, field.clone()))
                        .copied()
                        .unwrap_or(0);
                    if incoming_gen <= current_gen {
                        continue;
                    }
                    inner.field_gens.insert((key, field.clone()), incoming_gen);
                }
                if val == Val::Absent {
                    entry.remove(&field);
                } else {
                    entry.insert(field, val);
                }
                any = true;
            }
            if any {
                inner.dirty_states.insert(key);
            }
            any
        }
        Notification::SetChange { set, member, added } => {
            if !filter.sets.contains(&set) {
                return false;
            }
            let entry = inner.sets.entry(set.clone()).or_default();
            if added {
                entry.insert(member);
            } else {
                entry.remove(&member);
            }
            inner.dirty_sets.insert(set);
            true
        }
        Notification::QueueReady { queue } => {
            if !filter.queues.contains(&queue) {
                return false;
            }
            inner.dirty_queues.insert(queue);
            true
        }
        Notification::TopicEntry { .. } => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_notification_locked_ignores_stale_generations_and_applies_newer() {
        let spec = StateMirror::builder().state_all(StateKey::Vehicle).build();
        let filter = WatchFilter::from_spec(&spec);
        let mut inner = MirrorInner {
            states: BTreeMap::from([(
                StateKey::Vehicle,
                Hash::from([("speed".into(), Val::Int(50))]),
            )]),
            field_gens: BTreeMap::from([((StateKey::Vehicle, "speed".into()), 10)]),
            sets: BTreeMap::new(),
            dirty_states: BTreeSet::new(),
            dirty_sets: BTreeSet::new(),
            dirty_queues: BTreeSet::new(),
            generation: 1,
            wake_seq: 0,
            connected: true,
        };

        // Stale delta (gen 9 <= 10) must be ignored.
        let stale_gens = FieldGens::from([("speed".into(), 9)]);
        let changed = apply_notification_locked(
            &mut inner,
            &filter,
            Notification::StateDelta {
                key: StateKey::Vehicle,
                changed: vec![("speed".into(), Val::Int(10))],
            },
            &stale_gens,
        );
        assert!(!changed);
        assert_eq!(inner.states[&StateKey::Vehicle]["speed"], Val::Int(50));
        assert_eq!(inner.field_gens[&(StateKey::Vehicle, "speed".into())], 10);

        // Equal generation (gen 10 <= 10) must also be ignored.
        let eq_gens = FieldGens::from([("speed".into(), 10)]);
        assert!(!apply_notification_locked(
            &mut inner,
            &filter,
            Notification::StateDelta {
                key: StateKey::Vehicle,
                changed: vec![("speed".into(), Val::Int(20))],
            },
            &eq_gens,
        ));
        assert_eq!(inner.states[&StateKey::Vehicle]["speed"], Val::Int(50));

        // Newer generation (gen 11 > 10) must apply and update field_gens.
        let newer_gens = FieldGens::from([("speed".into(), 11)]);
        assert!(apply_notification_locked(
            &mut inner,
            &filter,
            Notification::StateDelta {
                key: StateKey::Vehicle,
                changed: vec![("speed".into(), Val::Int(65))],
            },
            &newer_gens,
        ));
        assert_eq!(inner.states[&StateKey::Vehicle]["speed"], Val::Int(65));
        assert_eq!(inner.field_gens[&(StateKey::Vehicle, "speed".into())], 11);
    }
}
