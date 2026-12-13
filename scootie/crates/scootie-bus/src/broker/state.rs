//! Core broker state, outbound per-connection queues, indexed subscriptions,
//! and non-blocking queue/RPC waiter structures.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex, MutexGuard};

use super::value::{is_absent_or_empty, set_val, Hash, Val};
use crate::settings::Schema;
use crate::state_keys_capnp::StateKey;
use crate::sys::{create_eventfd, drain_eventfd, signal_eventfd};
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

/// Shared wakeup channel from the broker state machine to an `epoll` reactor:
/// records which connections gained outbound bytes (or closed/overflowed) and
/// signals a single `eventfd`.
pub(super) struct ReactorWake {
    wake_fd: OwnedFd,
    dirty: Mutex<Vec<ConnId>>,
}

impl ReactorWake {
    pub(super) fn new() -> io::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            wake_fd: create_eventfd()?,
            dirty: Mutex::new(Vec::new()),
        }))
    }

    pub(super) fn raw_fd(&self) -> RawFd {
        self.wake_fd.as_raw_fd()
    }

    pub(super) fn notify(&self, conn: ConnId) {
        let mut g = self.dirty.lock();
        let was_empty = g.is_empty();
        g.push(conn);
        if was_empty {
            signal_eventfd(self.wake_fd.as_raw_fd());
        }
    }

    pub(super) fn take_dirty(&self) -> Vec<ConnId> {
        let mut g = self.dirty.lock();
        drain_eventfd(self.wake_fd.as_raw_fd());
        std::mem::take(&mut *g)
    }
}

pub(super) struct OutboundInner {
    pub(super) queue: VecDeque<Arc<[u8]>>,
    pub(super) pending_bytes: usize,
    pub(super) overflowed: bool,
    pub(super) closed: bool,
}

/// Shared outbound queue between the broker state machine and either the
/// `epoll` reactor (woken via [`ReactorWake`]) or an in-process test reader
/// (woken via `Condvar`).
pub(super) struct OutboundState {
    pub(super) inner: Mutex<OutboundInner>,
    reactor_wake: Option<Arc<ReactorWake>>,
    pub(super) cv: Condvar,
}

impl OutboundState {
    pub(super) fn new(reactor_wake: Option<Arc<ReactorWake>>) -> io::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            inner: Mutex::new(OutboundInner {
                queue: VecDeque::new(),
                pending_bytes: 0,
                overflowed: false,
                closed: false,
            }),
            reactor_wake,
            cv: Condvar::new(),
        }))
    }

    pub(super) fn push(&self, conn: ConnId, bytes: Arc<[u8]>) {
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
            drop(g);
            if let Some(wake) = &self.reactor_wake {
                wake.notify(conn);
            }
            self.cv.notify_all();
            return;
        }
        let was_empty = g.queue.is_empty();
        g.pending_bytes += n;
        g.queue.push_back(bytes);
        drop(g);
        if was_empty {
            if let Some(wake) = &self.reactor_wake {
                wake.notify(conn);
            }
        }
        self.cv.notify_one();
    }

    pub(super) fn wake(&self, conn: ConnId) {
        if let Some(wake) = &self.reactor_wake {
            wake.notify(conn);
        }
    }

    pub(super) fn close(&self, conn: ConnId) {
        let mut g = self.inner.lock();
        if !g.closed {
            g.closed = true;
            drop(g);
            if let Some(wake) = &self.reactor_wake {
                wake.notify(conn);
            }
            self.cv.notify_all();
        }
    }
}

/// One connected client's outbound side.
pub(super) struct Conn {
    pub(super) id: ConnId,
    pub(super) outbound: Arc<OutboundState>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.outbound.close(self.id);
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
                return Ok(bytes.to_vec());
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
                return Ok(bytes.to_vec());
            }
            if g.closed {
                return Err(RecvTimeoutError::Disconnected);
            }
            if self.state.cv.wait_until(&mut g, deadline).timed_out() {
                if let Some(bytes) = g.queue.pop_front() {
                    g.pending_bytes = g.pending_bytes.saturating_sub(bytes.len());
                    return Ok(bytes.to_vec());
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
    Queue {
        conn: ConnId,
        queue: String,
    },
}

/// Reverse-index key stored per connection for O(k) disconnect cleanup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SubKey {
    StateAll(StateKey),
    StateField(StateKey, String),
    Topic(String),
    Set(String),
    Queue(String),
}

/// Decoded transaction operation shared between dispatch and async durable commits.
#[derive(Clone)]
pub(super) enum DecodedOp {
    StateWrite {
        key: StateKey,
        fields: Vec<(String, Val)>,
        seed: bool,
    },
    SetAdd {
        set: String,
        member: String,
    },
    SetRemove {
        set: String,
        member: String,
    },
    TopicPublish {
        topic: String,
        payload: Vec<u8>,
        max_len: Option<u32>,
    },
    FaultRaise {
        group: String,
        code: String,
    },
    FaultClear {
        group: String,
        code: String,
    },
    Expire {
        key: StateKey,
        ttl_ms: u64,
    },
}

/// One in-flight routed RPC call resolved asynchronously by `RpcReply`,
/// handler disconnect, or reactor deadline sweep.
pub(super) struct PendingCall {
    pub(super) caller: ConnId,
    pub(super) req_id: u64,
    pub(super) handler: ConnId,
    pub(super) deadline: Option<Instant>,
}

/// One waiting `QueueReceive` caller registered on a named queue and resolved
/// asynchronously by `QueueSend`, disconnect, or reactor deadline sweep.
pub(super) struct QueueWaiter {
    pub(super) conn: ConnId,
    pub(super) req_id: u64,
    pub(super) deadline: Option<Instant>,
}

/// Captured pre-overlay values of an active named settings overlay. `None`
/// means the key was absent before applying the overlay: clearing drops it or
/// falls back to the schema default.
#[derive(Clone, Default)]
pub(super) struct OverlayBase {
    pub(super) name: String,
    pub(super) status_key: String,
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
    pub(super) state_all_subs: HashMap<StateKey, BTreeSet<ConnId>>,
    pub(super) state_field_subs: HashMap<(StateKey, String), BTreeSet<ConnId>>,
    pub(super) topic_subs: HashMap<String, BTreeSet<ConnId>>,
    pub(super) set_subs: HashMap<String, BTreeSet<ConnId>>,
    pub(super) queue_subs: HashMap<String, BTreeSet<ConnId>>,
    pub(super) conn_subs: HashMap<ConnId, Vec<SubKey>>,
    pub(super) conns: HashMap<ConnId, Conn>,
    pub(super) handlers: HashMap<String, ConnId>,
    pub(super) pending: HashMap<u64, PendingCall>,
    pub(super) schema: Schema,
    pub(super) settings_ready: bool,
    pub(super) seeded_fields: u32,
    /// The active named overlay and its pre-apply snapshot.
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

pub(super) fn apply_decoded_ops(inner: &mut MutexGuard<'_, Inner>, ops: Vec<DecodedOp>) -> bool {
    let mut settings_live_changed = false;
    for op in ops {
        match op {
            DecodedOp::StateWrite { key, fields, seed } => {
                inner.expire_now(key);
                let delta = apply_push(inner, key, fields, seed);
                if key == StateKey::Settings
                    && delta
                        .iter()
                        .any(|w| w.value_changed && !inner.schema.is_transient(&w.name))
                {
                    settings_live_changed = true;
                }
                inner.emit_state_delta(key, &delta);
            }
            DecodedOp::SetAdd { set, member } => {
                if inner
                    .sets
                    .entry(set.clone())
                    .or_default()
                    .insert(member.clone())
                {
                    inner.emit_set(&set, &member, true);
                }
            }
            DecodedOp::SetRemove { set, member } => {
                if inner.sets.entry(set.clone()).or_default().remove(&member) {
                    inner.emit_set(&set, &member, false);
                }
            }
            DecodedOp::TopicPublish {
                topic,
                payload,
                max_len,
            } => {
                let (seq, notify) = inner.append_topic(&topic, &payload, max_len);
                inner.emit_topic(&notify, seq, &payload);
            }
            DecodedOp::FaultRaise { group, code } => {
                inner.fault(&group, &code, true);
            }
            DecodedOp::FaultClear { group, code } => {
                inner.fault(&group, &code, false);
            }
            DecodedOp::Expire { key, ttl_ms } => {
                inner.expiry.insert(
                    key,
                    crate::sys::checked_deadline_ms(
                        Instant::now(),
                        ttl_ms,
                        crate::sys::MAX_DEADLINE_MS,
                    ),
                );
            }
        }
    }
    settings_live_changed
}

pub(super) fn encode_push_response(id: u64, seed: bool, delta: &[StateWrite]) -> Arc<[u8]> {
    wire::encode(|e| {
        let mut r = e.init_response();
        r.set_id(id);
        r.set_ok(true);
        if seed {
            let mut l = r.reborrow().init_seeded(delta.len() as u32);
            for (i, w) in delta.iter().enumerate() {
                let mut f = l.reborrow().get(i as u32);
                f.set_name(w.name.as_str());
                f.set_generation(w.generation);
                set_val(f.init_value(), &w.val);
            }
        } else {
            let changed: Vec<&StateWrite> = delta.iter().filter(|w| w.value_changed).collect();
            let mut l = r.reborrow().init_changed(changed.len() as u32);
            for (i, w) in changed.iter().enumerate() {
                l.set(i as u32, w.name.as_str());
            }
        }
    })
    .into()
}

pub(super) fn ok_response_msg(id: u64) -> Arc<[u8]> {
    wire::encode(|e| {
        let mut r = e.init_response();
        r.set_id(id);
        r.set_ok(true);
    })
    .into()
}

pub(super) fn topic_entry_msg(topic: &str, seq: u64, payload: &[u8]) -> Arc<[u8]> {
    wire::encode(|e| {
        let mut t = e.init_notify().init_topic_entry();
        t.set_topic(topic);
        t.set_seq(seq);
        t.set_payload(payload);
    })
    .into()
}

pub(super) fn queue_ready_msg(queue: &str) -> Arc<[u8]> {
    wire::encode(|e| {
        e.init_notify().set_queue_ready(queue);
    })
    .into()
}

pub(super) fn payload_response_msg(id: u64, payload: &[u8]) -> Arc<[u8]> {
    wire::encode(|e| {
        let mut r = e.init_response();
        r.set_id(id);
        r.set_ok(true);
        r.reborrow().set_payload(payload);
    })
    .into()
}

pub(super) fn error_response_msg(id: u64, msg: &str) -> Arc<[u8]> {
    wire::encode(|e| {
        let mut r = e.init_response();
        r.set_id(id);
        r.set_ok(false);
        r.set_error(msg);
    })
    .into()
}

fn encode_state_delta(key: StateKey, items: &[&StateWrite]) -> Arc<[u8]> {
    let generation = items.iter().map(|w| w.generation).max().unwrap_or(0);
    wire::encode(|e| {
        let mut d = e.init_notify().init_state_delta();
        d.set_key(key);
        d.set_generation(generation);
        let mut l = d.init_changed(items.len() as u32);
        for (i, w) in items.iter().enumerate() {
            let mut f = l.reborrow().get(i as u32);
            f.set_name(w.name.as_str());
            f.set_generation(w.generation);
            set_val(f.init_value(), &w.val);
        }
    })
    .into()
}

fn min_instant(acc: Option<Instant>, candidate: Instant) -> Option<Instant> {
    Some(match acc {
        Some(prev) => prev.min(candidate),
        None => candidate,
    })
}

impl Inner {
    /// Queue one outbound message. The queue is bounded by both bytes and
    /// messages; a client that overruns it is flagged for disconnect and
    /// receives nothing further.
    pub(super) fn send(&self, conn: ConnId, bytes: impl Into<Arc<[u8]>>) {
        let Some(c) = self.conns.get(&conn) else {
            return;
        };
        c.outbound.push(conn, bytes.into());
    }

    pub(super) fn wake_conn(&self, conn: ConnId) {
        if let Some(c) = self.conns.get(&conn) {
            c.outbound.wake(conn);
        }
    }

    pub(super) fn expire_now(&mut self, key: StateKey) {
        self.expire_now_at(key, Instant::now());
    }

    pub(super) fn expire_now_at(&mut self, key: StateKey, now: Instant) {
        if let Some(at) = self.expiry.get(&key) {
            if now >= *at {
                self.expiry.remove(&key);
                let removed = self.state.remove(&key);
                self.gens.remove(&key);
                if let Some(fields) = removed {
                    if !fields.is_empty() {
                        let delta: Vec<StateWrite> = fields
                            .into_keys()
                            .map(|name| {
                                self.next_generation += 1;
                                StateWrite {
                                    name,
                                    val: Val::Absent,
                                    generation: self.next_generation,
                                    value_changed: true,
                                }
                            })
                            .collect();
                        self.emit_state_delta(key, &delta);
                    }
                }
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
        // An identical write bumps the generation but is invisible to
        // subscribers. Early-return if nothing changed.
        let value_changed: Vec<&StateWrite> = changed.iter().filter(|w| w.value_changed).collect();
        if value_changed.is_empty() {
            return;
        }
        if let Some(conns) = self.state_all_subs.get(&key) {
            if !conns.is_empty() {
                let bytes = encode_state_delta(key, &value_changed);
                for &conn in conns {
                    self.send(conn, Arc::clone(&bytes));
                }
            }
        }
        if !self.state_field_subs.is_empty() {
            for w in &value_changed {
                if let Some(conns) = self.state_field_subs.get(&(key, w.name.clone())) {
                    if !conns.is_empty() {
                        let bytes = encode_state_delta(key, &[*w]);
                        for &conn in conns {
                            self.send(conn, Arc::clone(&bytes));
                        }
                    }
                }
            }
        }
    }

    pub(super) fn add_sub(&mut self, sub: Sub) {
        match sub {
            Sub::State { conn, key, field } => {
                if field.is_empty() {
                    if self.state_all_subs.entry(key).or_default().insert(conn) {
                        self.conn_subs
                            .entry(conn)
                            .or_default()
                            .push(SubKey::StateAll(key));
                    }
                } else if self
                    .state_field_subs
                    .entry((key, field.clone()))
                    .or_default()
                    .insert(conn)
                {
                    self.conn_subs
                        .entry(conn)
                        .or_default()
                        .push(SubKey::StateField(key, field));
                }
            }
            Sub::Topic { conn, topic } => {
                if self
                    .topic_subs
                    .entry(topic.clone())
                    .or_default()
                    .insert(conn)
                {
                    self.conn_subs
                        .entry(conn)
                        .or_default()
                        .push(SubKey::Topic(topic));
                }
            }
            Sub::Set { conn, set } => {
                if self.set_subs.entry(set.clone()).or_default().insert(conn) {
                    self.conn_subs
                        .entry(conn)
                        .or_default()
                        .push(SubKey::Set(set));
                }
            }
            Sub::Queue { conn, queue } => {
                if self
                    .queue_subs
                    .entry(queue.clone())
                    .or_default()
                    .insert(conn)
                {
                    self.conn_subs
                        .entry(conn)
                        .or_default()
                        .push(SubKey::Queue(queue));
                }
            }
        }
    }

    pub(super) fn remove_conn_subs(&mut self, conn: ConnId) {
        let Some(keys) = self.conn_subs.remove(&conn) else {
            return;
        };
        for key in keys {
            match key {
                SubKey::StateAll(k) => {
                    if let Some(set) = self.state_all_subs.get_mut(&k) {
                        set.remove(&conn);
                        if set.is_empty() {
                            self.state_all_subs.remove(&k);
                        }
                    }
                }
                SubKey::StateField(k, f) => {
                    if let Some(set) = self.state_field_subs.get_mut(&(k, f.clone())) {
                        set.remove(&conn);
                        if set.is_empty() {
                            self.state_field_subs.remove(&(k, f));
                        }
                    }
                }
                SubKey::Topic(t) => {
                    if let Some(set) = self.topic_subs.get_mut(&t) {
                        set.remove(&conn);
                        if set.is_empty() {
                            self.topic_subs.remove(&t);
                        }
                    }
                }
                SubKey::Set(s) => {
                    if let Some(set) = self.set_subs.get_mut(&s) {
                        set.remove(&conn);
                        if set.is_empty() {
                            self.set_subs.remove(&s);
                        }
                    }
                }
                SubKey::Queue(q) => {
                    if let Some(set) = self.queue_subs.get_mut(&q) {
                        set.remove(&conn);
                        if set.is_empty() {
                            self.queue_subs.remove(&q);
                        }
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn sub_count(&self) -> usize {
        self.conn_subs.values().map(Vec::len).sum()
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
        let Some(conns) = self.topic_subs.get(topic) else {
            return;
        };
        if conns.is_empty() {
            return;
        }
        let bytes = topic_entry_msg(topic, seq, payload);
        for &conn in conns {
            self.send(conn, Arc::clone(&bytes));
        }
    }

    pub(super) fn emit_set(&self, set: &str, member: &str, added: bool) {
        let Some(conns) = self.set_subs.get(set) else {
            return;
        };
        if conns.is_empty() {
            return;
        }
        let bytes: Arc<[u8]> = wire::encode(|e| {
            let mut c = e.init_notify().init_set_change();
            c.set_set(set);
            c.set_member(member);
            c.set_added(added);
        })
        .into();
        for &conn in conns {
            self.send(conn, Arc::clone(&bytes));
        }
    }

    pub(super) fn emit_queue_ready(&self, queue: &str) {
        let Some(conns) = self.queue_subs.get(queue) else {
            return;
        };
        if conns.is_empty() {
            return;
        }
        let bytes = queue_ready_msg(queue);
        for &conn in conns {
            self.send(conn, Arc::clone(&bytes));
        }
    }

    /// Pop the head live, non-expired `QueueWaiter` on `queue`, sending timeout
    /// replies to any expired waiters encountered along the way.
    pub(super) fn pop_live_queue_waiter(
        &mut self,
        queue: &str,
        now: Instant,
    ) -> Option<QueueWaiter> {
        let mut expired = Vec::new();
        let mut found = None;
        if let Some(waiters) = self.queue_waiters.get_mut(queue) {
            while let Some(w) = waiters.pop_front() {
                if !self.conns.contains_key(&w.conn) {
                    continue;
                }
                if w.deadline.is_some_and(|d| now >= d) {
                    expired.push((w.conn, w.req_id));
                    continue;
                }
                found = Some(w);
                break;
            }
            if waiters.is_empty() {
                self.queue_waiters.remove(queue);
            }
        }
        for (conn, req_id) in expired {
            self.send(
                conn,
                error_response_msg(req_id, "queue receive deadline exceeded"),
            );
        }
        found
    }

    /// Sweep expired state keys, timed-out queue waiters, and timed-out RPC
    /// calls at `now`. Returns the earliest remaining deadline across all three
    /// timer tables (`None` when idle -> 0 Hz wakeups).
    pub(super) fn sweep_timers_at(&mut self, now: Instant) -> Option<Instant> {
        let mut next: Option<Instant> = None;

        // 1. Proactive StateKey TTL expiry.
        let mut expired_keys = Vec::new();
        for (&key, &at) in &self.expiry {
            if at <= now {
                expired_keys.push(key);
            } else {
                next = min_instant(next, at);
            }
        }
        for key in expired_keys {
            self.expire_now_at(key, now);
        }

        // 2. QueueReceive deadlines.
        let mut timed_out_waiters = Vec::new();
        self.queue_waiters.retain(|_, waiters| {
            waiters.retain(|w| {
                if w.deadline.is_some_and(|d| d <= now) {
                    timed_out_waiters.push((w.conn, w.req_id));
                    false
                } else {
                    if let Some(d) = w.deadline {
                        next = min_instant(next, d);
                    }
                    true
                }
            });
            !waiters.is_empty()
        });
        for (conn, req_id) in timed_out_waiters {
            self.send(
                conn,
                error_response_msg(req_id, "queue receive deadline exceeded"),
            );
        }

        // 3. Routed RPC deadlines.
        let mut timed_out_rpcs = Vec::new();
        self.pending.retain(|_, p| {
            if p.deadline.is_some_and(|d| d <= now) {
                timed_out_rpcs.push((p.caller, p.req_id));
                false
            } else {
                if let Some(d) = p.deadline {
                    next = min_instant(next, d);
                }
                true
            }
        });
        for (caller, req_id) in timed_out_rpcs {
            self.send(caller, error_response_msg(req_id, "rpc deadline exceeded"));
        }

        next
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
