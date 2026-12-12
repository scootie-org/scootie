//! Push-based state and set mirror backed by a dedicated broker subscription
//! thread.
//!
//! Subscribes to the requested [`StateKey`]s (whole-hash or specific fields) and
//! sets, seeds initial snapshots on connect (and on every reconnect), and
//! applies incremental [`Notification::StateDelta`] and
//! [`Notification::SetChange`] updates in memory without periodic polling.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::broker::Val;
use crate::client::{BusError, Client, Notification};
use crate::state_keys_capnp::StateKey;

/// Callback invoked whenever mirrored state or set membership changes.
pub type WakeCallback = Arc<dyn Fn() + Send + Sync>;

/// Poll slice for idle `next_notification()` waits so `stop()`/`Drop` exits
/// promptly while active notifications still wake immediately.
const IDLE_POLL_SLICE: Duration = Duration::from_millis(100);
const RECONNECT_BACKOFF_START: Duration = Duration::from_millis(50);
const RECONNECT_BACKOFF_MAX: Duration = Duration::from_millis(500);
const SEED_IO_TIMEOUT: Duration = Duration::from_secs(2);

/// Specification of which state keys/fields and sets a [`StateMirror`] tracks.
#[derive(Default, Clone)]
pub struct MirrorSpec {
    /// `(key, field)` pairs to subscribe to; an empty `field` (`""`) subscribes
    /// to every field of `key`.
    pub state_keys: Vec<(StateKey, String)>,
    /// Broker set names to subscribe to via `set_subscribe`.
    pub sets: Vec<String>,
    /// Optional wake callback invoked (without holding internal locks) on every
    /// seed or incremental update.
    pub wake: Option<WakeCallback>,
}

impl std::fmt::Debug for MirrorSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MirrorSpec")
            .field("state_keys", &self.state_keys)
            .field("sets", &self.sets)
            .field("has_wake", &self.wake.is_some())
            .finish()
    }
}

impl MirrorSpec {
    pub fn new() -> Self {
        Self::default()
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

    /// Build the specification and immediately start the [`StateMirror`].
    pub fn start(self, addr: impl Into<PathBuf>, stop: Arc<AtomicBool>) -> StateMirror {
        StateMirror::start(addr, self.spec, stop)
    }
}

struct MirrorInner {
    states: BTreeMap<StateKey, BTreeMap<String, String>>,
    sets: BTreeMap<String, BTreeSet<String>>,
    dirty_states: BTreeSet<StateKey>,
    dirty_sets: BTreeSet<String>,
    generation: u64,
    connected: bool,
}

struct Shared {
    inner: Mutex<MirrorInner>,
    cvar: Condvar,
    stop: Arc<AtomicBool>,
    wake: Option<WakeCallback>,
}

impl Shared {
    fn notify_change(&self) {
        self.cvar.notify_all();
        if let Some(wake) = &self.wake {
            wake();
        }
    }
}

/// Filter table compiled from `MirrorSpec::state_keys`: `None` means every field
/// of the key is mirrored, `Some(fields)` restricts mirroring to those fields.
struct WatchFilter {
    state_keys: BTreeMap<StateKey, Option<BTreeSet<String>>>,
    sets: BTreeSet<String>,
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
        Self { state_keys, sets }
    }

    fn matches_field(&self, key: StateKey, field: &str) -> bool {
        match self.state_keys.get(&key) {
            None => false,
            Some(None) => true,
            Some(Some(fields)) => fields.contains(field),
        }
    }
}

/// Reusable push-based mirror of broker state hashes and sets.
pub struct StateMirror {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl StateMirror {
    /// Create a [`MirrorBuilder`] for configuring state keys, sets, and wake callback.
    pub fn builder() -> MirrorBuilder {
        MirrorBuilder::default()
    }

    /// Start a background subscriber thread connected to the broker Unix socket
    /// at `addr`.
    pub fn start(addr: impl Into<PathBuf>, spec: MirrorSpec, stop: Arc<AtomicBool>) -> Self {
        let path = addr.into();
        let wake = spec.wake.clone();
        let shared = Arc::new(Shared {
            inner: Mutex::new(MirrorInner {
                states: BTreeMap::new(),
                sets: BTreeMap::new(),
                dirty_states: BTreeSet::new(),
                dirty_sets: BTreeSet::new(),
                generation: 0,
                connected: false,
            }),
            cvar: Condvar::new(),
            stop: Arc::clone(&stop),
            wake,
        });

        let thread_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("scootie-state-mirror".into())
            .spawn(move || run_loop(path, spec, thread_shared))
            .expect("spawn scootie-state-mirror thread");

        Self {
            shared,
            thread: Mutex::new(Some(handle)),
        }
    }

    /// Like [`StateMirror::start`], attaching an explicit wake callback.
    pub fn start_with_wake(
        addr: impl Into<PathBuf>,
        mut spec: MirrorSpec,
        stop: Arc<AtomicBool>,
        wake: WakeCallback,
    ) -> Self {
        spec.wake = Some(wake);
        Self::start(addr, spec, stop)
    }

    /// Current change counter; starts at `0` and increments on every seed and
    /// every matching state/set notification.
    pub fn generation(&self) -> u64 {
        self.shared.inner.lock().generation
    }

    /// Whether the background subscriber currently holds a seeded broker session.
    pub fn is_connected(&self) -> bool {
        self.shared.inner.lock().connected
    }

    /// Block until [`StateMirror::generation`] differs from `since_gen`, the
    /// mirror is stopped, or `timeout` elapses. Returns the observed generation.
    pub fn wait_change(&self, since_gen: u64, timeout: Duration) -> u64 {
        let deadline = Instant::now() + timeout;
        let mut inner = self.shared.inner.lock();
        while inner.generation == since_gen && !self.shared.stop.load(Ordering::Relaxed) {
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

    /// Clone the mirrored fields for `key`.
    pub fn get_state(&self, key: StateKey) -> BTreeMap<String, String> {
        self.shared
            .inner
            .lock()
            .states
            .get(&key)
            .cloned()
            .unwrap_or_default()
    }

    /// Read a single mirrored field value for `key`.
    pub fn get_field(&self, key: StateKey, field: &str) -> Option<String> {
        self.shared
            .inner
            .lock()
            .states
            .get(&key)
            .and_then(|fields| fields.get(field))
            .cloned()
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
    /// previous `take_dirty` call.
    pub fn take_dirty(&self) -> (BTreeSet<StateKey>, BTreeSet<String>) {
        let mut inner = self.shared.inner.lock();
        let dirty_states = std::mem::take(&mut inner.dirty_states);
        let dirty_sets = std::mem::take(&mut inner.dirty_sets);
        (dirty_states, dirty_sets)
    }

    /// Signal the background subscriber thread to exit and wait for it to join.
    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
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

fn run_loop(path: PathBuf, spec: MirrorSpec, shared: Arc<Shared>) {
    let filter = WatchFilter::from_spec(&spec);
    let mut backoff = RECONNECT_BACKOFF_START;

    while !shared.stop.load(Ordering::Relaxed) {
        let mut client = match Client::connect(&path) {
            Ok(c) => c,
            Err(e) => {
                log::debug!("state-mirror: connect {} failed: {e}", path.display());
                sleep_interruptible(&shared.stop, backoff);
                backoff = (backoff * 2).min(RECONNECT_BACKOFF_MAX);
                continue;
            }
        };

        client.set_io_timeout(SEED_IO_TIMEOUT);
        client.set_work_deadline(None);

        if let Err(e) = subscribe_and_seed(&mut client, &spec, &filter, &shared) {
            log::warn!("state-mirror: subscribe/seed failed: {e}");
            shared.inner.lock().connected = false;
            sleep_interruptible(&shared.stop, backoff);
            backoff = (backoff * 2).min(RECONNECT_BACKOFF_MAX);
            continue;
        }

        backoff = RECONNECT_BACKOFF_START;

        while !shared.stop.load(Ordering::Relaxed) {
            client.set_work_deadline(Some(Instant::now() + IDLE_POLL_SLICE));
            match client.next_notification() {
                Ok(Notification::StateDelta { key, changed }) => {
                    apply_state_delta(&shared, &filter, key, changed);
                }
                Ok(Notification::SetChange { set, member, added }) => {
                    apply_set_change(&shared, &filter, set, member, added);
                }
                Ok(Notification::TopicEntry { .. }) => {}
                Err(BusError::Idle | BusError::WorkBudgetExhausted) => continue,
                Err(err) => {
                    if !shared.stop.load(Ordering::Relaxed) {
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

/// Subscribe before reading snapshots so no update between seed and subscription
/// can be missed.
fn subscribe_and_seed(
    client: &mut Client,
    spec: &MirrorSpec,
    filter: &WatchFilter,
    shared: &Shared,
) -> Result<(), BusError> {
    for (key, field) in &spec.state_keys {
        client.state_subscribe(*key, field)?;
    }
    for set in &filter.sets {
        client.set_subscribe(set)?;
    }

    let mut seeded_states: BTreeMap<StateKey, BTreeMap<String, String>> = BTreeMap::new();
    for &key in filter.state_keys.keys() {
        let hash = client.state_get(key)?;
        let mut fields = BTreeMap::new();
        for (name, val) in hash {
            if val != Val::Absent && filter.matches_field(key, &name) {
                fields.insert(name, val.to_string());
            }
        }
        seeded_states.insert(key, fields);
    }

    let mut seeded_sets: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for set in &filter.sets {
        let members = client.set_all(set)?;
        seeded_sets.insert(set.clone(), members.into_iter().collect());
    }

    {
        let mut inner = shared.inner.lock();
        for (key, fields) in seeded_states {
            inner.states.insert(key, fields);
            inner.dirty_states.insert(key);
        }
        for (set, members) in seeded_sets {
            inner.sets.insert(set.clone(), members);
            inner.dirty_sets.insert(set);
        }
        inner.connected = true;
        inner.generation = inner.generation.wrapping_add(1);
    }
    shared.notify_change();
    Ok(())
}

fn apply_state_delta(
    shared: &Shared,
    filter: &WatchFilter,
    key: StateKey,
    changed: Vec<(String, Val)>,
) {
    let mut any = false;
    {
        let mut inner = shared.inner.lock();
        let entry = inner.states.entry(key).or_default();
        for (field, val) in changed {
            if !filter.matches_field(key, &field) {
                continue;
            }
            if val == Val::Absent {
                entry.remove(&field);
            } else {
                entry.insert(field, val.to_string());
            }
            any = true;
        }
        if !any {
            return;
        }
        inner.dirty_states.insert(key);
        inner.generation = inner.generation.wrapping_add(1);
    }
    shared.notify_change();
}

fn apply_set_change(
    shared: &Shared,
    filter: &WatchFilter,
    set: String,
    member: String,
    added: bool,
) {
    if !filter.sets.contains(&set) {
        return;
    }
    {
        let mut inner = shared.inner.lock();
        let entry = inner.sets.entry(set.clone()).or_default();
        if added {
            entry.insert(member);
        } else {
            entry.remove(&member);
        }
        inner.dirty_sets.insert(set);
        inner.generation = inner.generation.wrapping_add(1);
    }
    shared.notify_change();
}

fn sleep_interruptible(stop: &AtomicBool, dur: Duration) {
    let deadline = Instant::now() + dur;
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(25)));
    }
}
