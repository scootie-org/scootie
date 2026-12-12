//! Core broker state, outbound per-connection queues, subscriptions, and
//! targeted queue/RPC waiter structures.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex, MutexGuard};

use super::value::{is_absent_or_empty, set_val, Hash, Val};
use crate::settings::Schema;
use crate::state_keys_capnp::StateKey;
use crate::wire;

pub type ConnId = u64;

/// Per-subscriber outbound byte cap: 8 MiB provides headroom for a healthy
/// burst while preventing a stuck client from exhausting broker memory. A
/// client that overruns either bound is disconnected.
pub(super) const OUTBOUND_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Message-count bound as well: many tiny messages must not grow the broker
/// without ever tripping the byte budget.
pub(super) const OUTBOUND_MAX_MESSAGES: usize = 1024;
/// Maximum queued items per named queue.
pub(super) const QUEUE_MAX_ITEMS: usize = 1024;
/// Maximum byte length of a single queue or topic payload.
pub(super) const MAX_PAYLOAD_BYTES: usize = 1024 * 1024;
/// Default retained history cap when `TopicPublish.maxLen == 0`.
pub(super) const TOPIC_DEFAULT_MAX_LEN: u32 = 256;
/// Hard ceiling for `TopicPublish.maxLen` so a client cannot request unbounded retention.
pub(super) const TOPIC_MAX_LEN: u32 = 4096;

/// The fault the broker raises when the settings store cannot be persisted.
/// Adds `system:fault` set membership plus one `events:faults` entry; consumers
/// read the set/topic rather than the broker log.
pub(super) const DATA_STORE_GROUP: &str = "system";
pub(super) const DATA_STORE_CODE: &str = "data-store-unwritable";

fn create_eventfd() -> OwnedFd {
    // SAFETY: valid flags for eventfd(2).
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    assert!(fd >= 0, "eventfd failed: {}", io::Error::last_os_error());
    // SAFETY: `fd` is a newly created valid descriptor owned by this struct.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

pub(super) fn signal_eventfd(fd: RawFd) {
    let val: u64 = 1;
    // SAFETY: writing an 8-byte u64 counter increment to a non-blocking eventfd.
    // EAGAIN means the counter is already non-zero (readable).
    unsafe {
        let _ = libc::write(fd, (&val as *const u64).cast(), 8);
    }
}

pub(super) fn drain_eventfd(fd: RawFd) {
    let mut val: u64 = 0;
    // SAFETY: reading an 8-byte u64 counter from a non-blocking eventfd.
    unsafe {
        let _ = libc::read(fd, (&mut val as *mut u64).cast(), 8);
    }
}

pub(super) struct OutboundInner {
    pub(super) queue: VecDeque<Vec<u8>>,
    pub(super) pending_bytes: usize,
    pub(super) overflowed: bool,
    pub(super) closed: bool,
}

/// Shared outbound queue between the broker state machine and a connection's
/// socket writer thread (woken via `eventfd`) or in-process test reader
/// (woken via `Condvar`).
pub(super) struct OutboundState {
    pub(super) inner: Mutex<OutboundInner>,
    pub(super) wake_fd: OwnedFd,
    pub(super) cv: Condvar,
}

impl OutboundState {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(OutboundInner {
                queue: VecDeque::new(),
                pending_bytes: 0,
                overflowed: false,
                closed: false,
            }),
            wake_fd: create_eventfd(),
            cv: Condvar::new(),
        })
    }

    pub(super) fn push(&self, conn: ConnId, bytes: Vec<u8>) {
        let mut g = self.inner.lock();
        if g.overflowed || g.closed {
            return;
        }
        let n = bytes.len();
        if g.queue.len() >= OUTBOUND_MAX_MESSAGES
            || g.pending_bytes.saturating_add(n) > OUTBOUND_MAX_BYTES
        {
            g.overflowed = true;
            log::warn!(
                "scootie-broker: connection {conn} outbound queue over {OUTBOUND_MAX_BYTES} bytes / {OUTBOUND_MAX_MESSAGES} messages; disconnecting slow client"
            );
            signal_eventfd(self.wake_fd.as_raw_fd());
            self.cv.notify_all();
            return;
        }
        let was_empty = g.queue.is_empty();
        g.pending_bytes += n;
        g.queue.push_back(bytes);
        if was_empty {
            signal_eventfd(self.wake_fd.as_raw_fd());
        }
        self.cv.notify_one();
    }

    pub(super) fn close(&self) {
        let mut g = self.inner.lock();
        if !g.closed {
            g.closed = true;
            signal_eventfd(self.wake_fd.as_raw_fd());
            self.cv.notify_all();
        }
    }

    pub(super) fn wake_raw_fd(&self) -> RawFd {
        self.wake_fd.as_raw_fd()
    }
}

/// One connected client's outbound side.
pub(super) struct Conn {
    pub(super) outbound: Arc<OutboundState>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.outbound.close();
    }
}

/// The receive end of a connection's outbound channel. Dequeuing frees the byte
/// budget, so the accounting lives on the receive side.
pub struct Outbound {
    pub(super) state: Arc<OutboundState>,
}

impl Outbound {
    pub fn recv(&self) -> Result<Vec<u8>, mpsc::RecvError> {
        let mut g = self.state.inner.lock();
        loop {
            if let Some(bytes) = g.queue.pop_front() {
                g.pending_bytes = g.pending_bytes.saturating_sub(bytes.len());
                return Ok(bytes);
            }
            if g.closed {
                return Err(mpsc::RecvError);
            }
            self.state.cv.wait(&mut g);
        }
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<Vec<u8>, RecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        let mut g = self.state.inner.lock();
        loop {
            if let Some(bytes) = g.queue.pop_front() {
                g.pending_bytes = g.pending_bytes.saturating_sub(bytes.len());
                return Ok(bytes);
            }
            if g.closed {
                return Err(RecvTimeoutError::Disconnected);
            }
            if self.state.cv.wait_until(&mut g, deadline).timed_out() {
                if let Some(bytes) = g.queue.pop_front() {
                    g.pending_bytes = g.pending_bytes.saturating_sub(bytes.len());
                    return Ok(bytes);
                }
                return if g.closed {
                    Err(RecvTimeoutError::Disconnected)
                } else {
                    Err(RecvTimeoutError::Timeout)
                };
            }
        }
    }

    /// True once the broker has given up on this client's slow reading.
    pub fn overflowed(&self) -> bool {
        self.state.inner.lock().overflowed
    }
}

pub(super) struct Topic {
    pub(super) entries: VecDeque<(u64, Vec<u8>)>,
    pub(super) next_seq: u64,
    pub(super) max_len: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Sub {
    State {
        conn: ConnId,
        key: StateKey,
        field: String,
    },
    Topic {
        conn: ConnId,
        topic: String,
    },
    Set {
        conn: ConnId,
        set: String,
    },
}

pub(super) fn sub_conn(s: &Sub) -> ConnId {
    match s {
        Sub::State { conn, .. } | Sub::Topic { conn, .. } | Sub::Set { conn, .. } => *conn,
    }
}

/// One in-flight routed RPC call with a one-shot reply channel waking only its
/// caller thread.
pub(super) struct PendingCall {
    pub(super) caller: ConnId,
    pub(super) handler: ConnId,
    pub(super) tx: mpsc::SyncSender<(Vec<u8>, String)>,
}

/// One blocked `QueueReceive` caller registered on a named queue.
pub(super) struct QueueWaiter {
    pub(super) id: u64,
    pub(super) conn: ConnId,
    pub(super) tx: mpsc::SyncSender<()>,
}

/// Captured pre-overlay values of the service-mode keys. `None` means the key
/// was absent before applying the overlay: clearing drops it or falls back to
/// the schema default.
#[derive(Clone, Default)]
pub(super) struct OverlayBase {
    pub(super) values: BTreeMap<String, Option<String>>,
}

/// One accepted state write. Every write advances the generation;
/// `value_changed` tracks whether the stored value actually changed for the
/// response's `changed` list, subscriber notifications, and settings persistence.
pub(super) struct StateWrite {
    pub(super) name: String,
    pub(super) val: Val,
    pub(super) generation: u64,
    pub(super) value_changed: bool,
}

pub(super) struct Inner {
    pub(super) state: HashMap<StateKey, Hash>,
    /// Per-field write counter. It advances on every accepted state write,
    /// including a write that repeats the current value, so an identical
    /// consecutive write is still observable (`bus.capnp` `Field.generation`).
    pub(super) gens: HashMap<StateKey, BTreeMap<String, u64>>,
    pub(super) next_generation: u64,
    pub(super) expiry: HashMap<StateKey, Instant>,
    pub(super) queues: HashMap<String, VecDeque<Vec<u8>>>,
    pub(super) queue_waiters: HashMap<String, VecDeque<QueueWaiter>>,
    pub(super) topics: HashMap<String, Topic>,
    pub(super) sets: HashMap<String, BTreeSet<String>>,
    pub(super) subs: Vec<Sub>,
    pub(super) conns: HashMap<ConnId, Conn>,
    pub(super) handlers: HashMap<String, ConnId>,
    pub(super) pending: HashMap<u64, PendingCall>,
    pub(super) schema: Schema,
    pub(super) settings_ready: bool,
    pub(super) seeded_fields: u32,
    /// The active service-mode overlay and its pre-apply snapshot.
    pub(super) overlay: Option<OverlayBase>,
    /// A settings persist (`/data/settings.toml` temp+rename) has failed and
    /// the `system`/`data-store-unwritable` fault has been raised. The flag
    /// makes the fault and its log line transitions, not per-write events.
    pub(super) data_store_fault: bool,
}

/// The one hash-write primitive: apply a `State.push` or `State.seedIfAbsent`
/// to one hash, returning the written fields with the generation each write received.
pub(super) fn apply_push(
    inner: &mut MutexGuard<'_, Inner>,
    key: StateKey,
    fields: Vec<(String, Val)>,
    seed: bool,
) -> Vec<StateWrite> {
    let mut delta = Vec::new();
    for (name, val) in fields {
        if seed && !is_absent_or_empty(inner.state.get(&key).and_then(|h| h.get(&name))) {
            continue;
        }
        let previous = inner.state.get(&key).and_then(|h| h.get(&name));
        if val == Val::Absent && previous.is_none() {
            continue;
        }
        let value_changed = previous != Some(&val);
        let generation = inner.bump_generation(key, &name);
        let hash = inner.state.entry(key).or_default();
        if val == Val::Absent {
            hash.remove(&name);
        } else {
            hash.insert(name.clone(), val.clone());
        }
        delta.push(StateWrite {
            name,
            val,
            generation,
            value_changed,
        });
    }
    delta
}

pub(super) fn topic_entry_msg(topic: &str, seq: u64, payload: &[u8]) -> Vec<u8> {
    wire::encode(|e| {
        let mut t = e.init_notify().init_topic_entry();
        t.set_topic(topic);
        t.set_seq(seq);
        t.set_payload(payload);
    })
}

impl Inner {
    /// Queue one outbound message. The queue is bounded by both bytes and
    /// messages; a client that overruns it is flagged for disconnect and
    /// receives nothing further. Its writer thread wakes via `eventfd`, closes
    /// the socket, and the reader side tears the connection down.
    pub(super) fn send(&self, conn: ConnId, bytes: Vec<u8>) {
        let Some(c) = self.conns.get(&conn) else {
            return;
        };
        c.outbound.push(conn, bytes);
    }

    pub(super) fn expire_now(&mut self, key: StateKey) {
        if let Some(at) = self.expiry.get(&key) {
            if Instant::now() >= *at {
                self.expiry.remove(&key);
                self.state.remove(&key);
            }
        }
    }

    /// Assign the next write generation to one field.
    pub(super) fn bump_generation(&mut self, key: StateKey, field: &str) -> u64 {
        self.next_generation += 1;
        self.gens
            .entry(key)
            .or_default()
            .insert(field.to_string(), self.next_generation);
        self.next_generation
    }

    pub(super) fn emit_state_delta(&self, key: StateKey, changed: &[StateWrite]) {
        for sub in &self.subs {
            if let Sub::State {
                conn,
                key: k,
                field,
            } = sub
            {
                if *k != key {
                    continue;
                }
                // An identical write bumps the generation but is invisible to
                // subscribers. The reply's `changed` list is filtered by the
                // caller; this is the notification half.
                let filtered: Vec<&StateWrite> = if field.is_empty() {
                    changed.iter().filter(|w| w.value_changed).collect()
                } else {
                    changed
                        .iter()
                        .filter(|w| w.value_changed && w.name == *field)
                        .collect()
                };
                if filtered.is_empty() {
                    continue;
                }
                let generation = filtered.iter().map(|w| w.generation).max().unwrap_or(0);
                let bytes = wire::encode(|e| {
                    let mut d = e.init_notify().init_state_delta();
                    d.set_key(key);
                    d.set_generation(generation);
                    let mut l = d.init_changed(filtered.len() as u32);
                    for (i, w) in filtered.iter().enumerate() {
                        let mut f = l.reborrow().get(i as u32);
                        f.set_name(w.name.as_str());
                        f.set_generation(w.generation);
                        set_val(f.init_value(), &w.val);
                    }
                });
                self.send(*conn, bytes);
            }
        }
    }

    pub(super) fn add_sub(&mut self, sub: Sub) {
        if !self.subs.contains(&sub) {
            self.subs.push(sub);
        }
    }

    pub(super) fn append_topic(
        &mut self,
        topic: &str,
        payload: &[u8],
        max_len: Option<u32>,
    ) -> (u64, String) {
        let tp = self
            .topics
            .entry(topic.to_string())
            .or_insert_with(|| Topic {
                entries: VecDeque::new(),
                next_seq: 1,
                max_len: None,
            });
        if let Some(m) = max_len {
            tp.max_len = Some(m.min(TOPIC_MAX_LEN));
        }
        let seq = tp.next_seq;
        tp.next_seq += 1;
        tp.entries.push_back((seq, payload.to_vec()));
        let cap = tp.max_len.unwrap_or(TOPIC_DEFAULT_MAX_LEN) as usize;
        while tp.entries.len() > cap {
            tp.entries.pop_front();
        }
        (seq, topic.to_string())
    }

    pub(super) fn emit_topic(&self, topic: &str, seq: u64, payload: &[u8]) {
        let bytes = topic_entry_msg(topic, seq, payload);
        for sub in &self.subs {
            if let Sub::Topic { conn, topic: t } = sub {
                if t == topic {
                    self.send(*conn, bytes.clone());
                }
            }
        }
    }

    pub(super) fn emit_set(&self, set: &str, member: &str, added: bool) {
        for sub in &self.subs {
            if let Sub::Set { conn, set: s } = sub {
                if s == set {
                    let bytes = wire::encode(|e| {
                        let mut c = e.init_notify().init_set_change();
                        c.set_set(set);
                        c.set_member(member);
                        c.set_added(added);
                    });
                    self.send(*conn, bytes);
                }
            }
        }
    }

    /// Pop and signal only the head waiter registered on `queue`. Skips waiters
    /// whose receivers have already dropped.
    pub(super) fn wake_queue_waiter(&mut self, queue: &str) {
        while let Some(waiters) = self.queue_waiters.get_mut(queue) {
            let Some(waiter) = waiters.pop_front() else {
                self.queue_waiters.remove(queue);
                break;
            };
            if waiters.is_empty() {
                self.queue_waiters.remove(queue);
            }
            match waiter.tx.try_send(()) {
                Ok(()) | Err(mpsc::TrySendError::Full(())) => break,
                Err(mpsc::TrySendError::Disconnected(())) => continue,
            }
        }
    }

    /// Remove a specific waiter entry by `waiter_id` (used on timeout or
    /// disconnect cleanup).
    pub(super) fn remove_queue_waiter(&mut self, queue: &str, waiter_id: u64) {
        if let Some(waiters) = self.queue_waiters.get_mut(queue) {
            waiters.retain(|w| w.id != waiter_id);
            if waiters.is_empty() {
                self.queue_waiters.remove(queue);
            }
        }
    }

    /// The fault-script semantics: mutate the set, and only when it actually
    /// changed, append to `events:faults` and notify subscribers. Returns
    /// whether the set changed.
    pub(super) fn fault(&mut self, group: &str, code: &str, raise: bool) -> bool {
        let set_name = format!("{group}:fault");
        let changed = {
            let set = self.sets.entry(set_name.clone()).or_default();
            if raise {
                set.insert(code.to_string())
            } else {
                set.remove(code)
            }
        };
        if changed {
            if raise {
                log::warn!("fault raised: {group}/{code}");
            } else {
                log::info!("fault cleared: {group}/{code}");
            }
            self.emit_set(&set_name, code, raise);
            let payload = format!("{}\t{}\t{}", if raise { "+" } else { "-" }, code, group);
            let (seq, notify) = self.append_topic("events:faults", payload.as_bytes(), Some(200));
            self.emit_topic(&notify, seq, payload.as_bytes());
        }
        changed
    }
}
