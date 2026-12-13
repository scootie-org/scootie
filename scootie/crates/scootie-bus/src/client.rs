//! Typed Rust client for the scootie bus.

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::broker::{Hash, Val};
use crate::bus_capnp as cap;
use crate::state_keys_capnp::StateKey;
use crate::wire;
use crate::Origin;

/// A queue message decoded with its [`Origin`].
pub type TaggedMessage = (Origin, Vec<u8>);

/// One read operation in a pipelined [`Client::read_batch`] request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadOp {
    StateGet(StateKey),
    SetAll(String),
}

/// One result returned by [`Client::read_batch`], matching the request order.
#[derive(Clone, Debug, PartialEq)]
pub enum ReadResult {
    State(Hash),
    Set(Vec<String>),
}

/// Typed error returned by [`Client`] operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusError {
    /// Subscription poll elapsed with no inbound message; the connection is healthy.
    Idle,
    /// An exchange or I/O deadline elapsed.
    Timeout,
    /// Transport failure or disconnected broker socket.
    Disconnected(String),
    /// Wire framing, Cap'n Proto decode, or unexpected message variant error.
    Protocol(String),
    /// The broker processed the request and returned an application-level error.
    Broker(String),
}

impl BusError {
    pub fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }

    /// The exchange ran out of time rather than failing for another reason.
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout)
    }

    pub fn is_disconnected(&self) -> bool {
        matches!(self, Self::Disconnected(_))
    }

    /// Classify an I/O error from the broker transport.
    pub fn from_io(err: std::io::Error) -> Self {
        match err.kind() {
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => Self::Timeout,
            _ => Self::Disconnected(err.to_string()),
        }
    }
}

impl std::fmt::Display for BusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Idle => f.write_str(BROKER_IDLE),
            Self::Timeout => f.write_str(EXCHANGE_TIMED_OUT),
            Self::Disconnected(s) | Self::Protocol(s) | Self::Broker(s) => f.write_str(s),
        }
    }
}

impl std::error::Error for BusError {}

impl From<BusError> for String {
    fn from(err: BusError) -> Self {
        err.to_string()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    Empty,
    Hash(Hash),
    Changed(Vec<String>),
    Members(Vec<String>),
    Has(bool),
    Payload(Vec<u8>),
    Seq(u64),
    Status {
        settings_ready: bool,
        seeded_fields: u32,
    },
    Seeded(Vec<(String, Val)>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Response {
    pub id: u64,
    pub ok: bool,
    pub error: String,
    pub body: Body,
    pub generations: BTreeMap<String, u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Notification {
    StateDelta {
        key: StateKey,
        changed: Vec<(String, Val)>,
    },
    TopicEntry {
        topic: String,
        seq: u64,
        payload: Vec<u8>,
    },
    SetChange {
        set: String,
        member: String,
        added: bool,
    },
    QueueReady {
        queue: String,
    },
}

/// An inbound `rpcInvoke` the broker routed to this connection.
#[derive(Clone, Debug, PartialEq)]
pub struct Invoke {
    pub call_id: u64,
    pub method: String,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Inbound {
    Response(Response),
    Notification(Notification),
    Invoke(Invoke),
}

#[derive(Clone, Debug, PartialEq)]
enum Subscription {
    State(StateKey, String),
    Topic(String),
    Set(String),
    Queue(String),
    Rpc(String),
}

const BROKER_IDLE: &str = "broker idle";
const EXCHANGE_TIMED_OUT: &str = "broker exchange timed out";

pub(crate) type FieldGens = BTreeMap<String, u64>;

enum RawInbound {
    Response(Response),
    Notification(Notification, FieldGens),
    Invoke(Invoke),
}

/// A connection owns publications and registrations, never queued commands.
/// Transport failure makes the current operation uncertain: it is NOT retried.
/// The next operation reconnects and restores only idempotent session state.
pub struct Client {
    stream: UnixStream,
    path: std::path::PathBuf,
    connected: bool,
    retry_at: Instant,
    timeout: Duration,
    generation: u64,
    receive_bytes: Vec<u8>,
    receive_deadline: Option<Instant>,
    next_id: u64,
    queued: VecDeque<(Notification, FieldGens)>,
    queued_invokes: VecDeque<Invoke>,
    subscriptions: Vec<Subscription>,
    publications: BTreeMap<u16, (StateKey, Hash)>,
    reconnect_overrides: BTreeMap<(u16, String), Val>,
    expiries: BTreeMap<u16, Instant>,
    sets: BTreeMap<(String, String), bool>,
    faults: BTreeMap<(String, String), bool>,
}

const DEFAULT_TIMEOUT: Duration = Duration::from_millis(250);
const RECONNECT_DELAY: Duration = Duration::from_millis(100);
/// Upper bound on finite wire wait deadlines (`queue_receive` / `rpc_call`).
const MAX_WAIT_DEADLINE_MS: u64 = 60_000;

// ---------------------------------------------------------------------------
// Command origin tag — the exact bytes live here and nowhere else.
// ---------------------------------------------------------------------------

/// Highest on-wire role tag: `1` owner, `2` guest, `3` anonymous.
const ORIGIN_TAG_MAX_ROLE: u8 = 3;
/// Length of a remote header: `[tag][scopes: u16 LE]`.
const ORIGIN_HEADER_LEN: usize = 3;

/// `Ok(None)` means "send the payload untagged" (local commands).
fn tag_encode(origin: Origin, payload: &[u8]) -> Result<Option<Vec<u8>>, BusError> {
    let Origin::Remote { role, scopes } = origin else {
        return Ok(None);
    };
    if !(1..=ORIGIN_TAG_MAX_ROLE).contains(&role) {
        return Err(BusError::Protocol(format!(
            "origin role {role} has no on-wire tag"
        )));
    }
    if payload.is_empty() {
        return Err(BusError::Protocol(
            "a tagged command needs a non-empty verb".into(),
        ));
    }
    let mut tagged = Vec::with_capacity(ORIGIN_HEADER_LEN + payload.len());
    tagged.push(role);
    tagged.extend_from_slice(&scopes.to_le_bytes());
    tagged.extend_from_slice(payload);
    Ok(Some(tagged))
}

/// A tag is decoded only when a non-empty verb follows it; every other payload
/// is a local command whose bytes are untouched.
fn tag_decode(mut payload: Vec<u8>) -> TaggedMessage {
    if payload.len() > ORIGIN_HEADER_LEN && (1..=ORIGIN_TAG_MAX_ROLE).contains(&payload[0]) {
        let role = payload[0];
        let scopes = u16::from_le_bytes([payload[1], payload[2]]);
        payload.drain(..ORIGIN_HEADER_LEN);
        return (Origin::Remote { role, scopes }, payload);
    }
    (Origin::Local, payload)
}

impl Client {
    pub fn connect(path: &Path) -> std::io::Result<Client> {
        let stream = super::connection::connect(path, DEFAULT_TIMEOUT)?;
        Ok(Client {
            stream,
            path: path.to_owned(),
            connected: true,
            retry_at: Instant::now(),
            timeout: DEFAULT_TIMEOUT,
            generation: 1,
            receive_bytes: Vec::new(),
            receive_deadline: None,
            next_id: 1,
            queued: VecDeque::new(),
            queued_invokes: VecDeque::new(),
            subscriptions: Vec::new(),
            publications: BTreeMap::new(),
            reconnect_overrides: BTreeMap::new(),
            expiries: BTreeMap::new(),
            sets: BTreeMap::new(),
            faults: BTreeMap::new(),
        })
    }

    /// Bound an entire ordinary exchange, including session restoration.
    pub fn set_io_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout.max(Duration::from_millis(1));
    }

    /// The exchange ran out of time rather than failing for another reason.
    pub fn is_timeout(error: &str) -> bool {
        error == EXCHANGE_TIMED_OUT
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Underlying socket file descriptor for `poll(2)`/`epoll(2)` readiness
    /// checks while connected, or `None` when disconnected.
    pub fn raw_fd(&self) -> Option<RawFd> {
        self.connected.then(|| self.stream.as_raw_fd())
    }

    /// Register a conservative value to replay for `(key, field)` on reconnect
    /// instead of the last pushed value (e.g. resetting a session-local
    /// confirmation flag until re-verified after a broker restart).
    pub fn set_reconnect_override(&mut self, key: StateKey, field: impl Into<String>, val: Val) {
        let field = field.into();
        if let Some((_, hash)) = self.publications.get_mut(&(key as u16)) {
            if hash.contains_key(&field) {
                hash.insert(field.clone(), val.clone());
            }
        }
        self.reconnect_overrides.insert((key as u16, field), val);
    }

    fn deadline(&self, timeout: Duration) -> Instant {
        Instant::now() + timeout
    }

    fn failed(&mut self) {
        if self.connected {
            log::warn!("bus connection lost; scheduling reconnect");
        }
        self.connected = false;
        self.receive_bytes.clear();
        self.receive_deadline = None;
        self.retry_at = Instant::now() + RECONNECT_DELAY;
        self.queued.clear();
        self.queued_invokes.clear();
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }

    fn ensure_connected(&mut self, deadline: Instant) -> Result<(), BusError> {
        remaining(deadline)?;
        if self.connected {
            return Ok(());
        }
        if Instant::now() < self.retry_at {
            return Err(BusError::Disconnected("broker reconnect pending".into()));
        }
        let stream = match super::connection::connect(&self.path, remaining(deadline)?) {
            Ok(s) => s,
            Err(e) => {
                self.retry_at = Instant::now() + RECONNECT_DELAY;
                return Err(BusError::from_io(e));
            }
        };
        self.stream = stream;
        self.connected = true;
        self.generation = self.generation.wrapping_add(1);
        if let Err(e) = self.restore(deadline) {
            self.failed();
            return Err(e);
        }
        Ok(())
    }

    fn restore(&mut self, deadline: Instant) -> Result<(), BusError> {
        let now = Instant::now();
        let mut ops = Vec::new();
        for (id, (key, hash)) in &self.publications {
            if self.expiries.get(id).is_some_and(|d| *d <= now) {
                continue;
            }
            ops.push(Op::Push(
                *key,
                hash.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            ));
            if let Some(d) = self.expiries.get(id) {
                ops.push(Op::Expire(
                    *key,
                    d.saturating_duration_since(now).as_millis().max(1) as u64,
                ));
            }
        }
        for ((set, member), add) in &self.sets {
            ops.push(if *add {
                Op::SetAdd(set.clone(), member.clone())
            } else {
                Op::SetRemove(set.clone(), member.clone())
            });
        }
        for ((group, code), raised) in &self.faults {
            ops.push(if *raised {
                Op::FaultRaise {
                    group: group.clone(),
                    code: code.clone(),
                }
            } else {
                Op::FaultClear {
                    group: group.clone(),
                    code: code.clone(),
                }
            });
        }
        if !ops.is_empty() {
            let resp = self.exchange(
                |r| fill_transaction(r.reborrow().init_transaction(), &ops),
                deadline,
            )?;
            if !resp.ok {
                return Err(BusError::Broker(resp.error));
            }
        }
        let subs = self.subscriptions.clone();
        for sub in &subs {
            let resp = self.exchange(
                |r| match sub {
                    Subscription::State(key, field) => {
                        let mut x = r.reborrow().init_state_subscribe();
                        x.set_key(*key);
                        x.set_field(field);
                    }
                    // A peer restart resets sequence numbers. Consumers must be
                    // idempotent; replay the retained stream from its new beginning.
                    Subscription::Topic(topic) => {
                        let mut x = r.reborrow().init_topic_subscribe();
                        x.set_topic(topic);
                        x.set_from_seq(0);
                    }
                    Subscription::Set(set) => r.reborrow().init_set_subscribe().set_set(set),
                    Subscription::Queue(queue) => r.set_queue_subscribe(queue),
                    Subscription::Rpc(method) => r.set_rpc_register(method),
                },
                deadline,
            )?;
            if !resp.ok {
                return Err(BusError::Broker(resp.error));
            }
        }
        log::info!("bus connection restored; subscriptions and owned state restored");
        Ok(())
    }

    fn remember_subscription(&mut self, sub: Subscription) {
        if !self.subscriptions.contains(&sub) {
            self.subscriptions.push(sub);
        }
    }

    fn remember_push(&mut self, key: StateKey, fields: &[(String, Val)]) {
        // Settings are authoritative persisted user intent, not client-owned
        // telemetry. Replaying them could undo changes made by another client.
        if key == StateKey::Settings {
            return;
        }
        if self
            .expiries
            .get(&(key as u16))
            .is_some_and(|d| *d <= Instant::now())
        {
            self.expiries.remove(&(key as u16));
            self.publications.remove(&(key as u16));
        }
        let entry = self
            .publications
            .entry(key as u16)
            .or_insert_with(|| (key, Hash::new()));
        for (k, v) in fields {
            let value = self
                .reconnect_overrides
                .get(&(key as u16, k.clone()))
                .cloned()
                .unwrap_or_else(|| v.clone());
            entry.1.insert(k.clone(), value);
        }
    }

    fn remember_ops(&mut self, ops: &[Op], at: Instant) {
        for op in ops {
            match op {
                Op::Push(k, f) => self.remember_push(*k, f),
                Op::SetAdd(s, m) => {
                    self.sets.insert((s.clone(), m.clone()), true);
                }
                Op::SetRemove(s, m) => {
                    self.sets.insert((s.clone(), m.clone()), false);
                }
                Op::FaultRaise { group, code } => {
                    self.faults.insert((group.clone(), code.clone()), true);
                }
                Op::FaultClear { group, code } => {
                    self.faults.insert((group.clone(), code.clone()), false);
                }
                Op::Expire(k, ms) => {
                    self.expiries.insert(
                        *k as u16,
                        crate::sys::checked_deadline_ms(at, *ms, crate::sys::MAX_DEADLINE_MS),
                    );
                }
                Op::TopicPublish(..) => {}
            }
        }
    }

    /// Read one message, anything the broker sends.
    pub fn read(&mut self) -> Result<Inbound, BusError> {
        let deadline = self.deadline(self.timeout);
        self.ensure_connected(deadline)?;
        if let Some(invoke) = self.queued_invokes.pop_front() {
            return Ok(Inbound::Invoke(invoke));
        }
        if let Some((note, _)) = self.queued.pop_front() {
            return Ok(Inbound::Notification(note));
        }
        // Idle subscriptions may wait indefinitely without creating a false
        // disconnect. Once any bytes arrive, the whole frame has a deadline.
        if self.receive_bytes.is_empty() {
            super::connection::wait_readable(&self.stream, Duration::from_secs(1))?;
        }
        let result = self
            .read_frame_raw(self.deadline(self.timeout))
            .map(|raw| match raw {
                RawInbound::Response(r) => Inbound::Response(r),
                RawInbound::Notification(n, _) => Inbound::Notification(n),
                RawInbound::Invoke(inv) => Inbound::Invoke(inv),
            });
        if result.is_err() {
            self.failed();
        }
        result
    }

    fn read_frame_raw(&mut self, deadline: Instant) -> Result<RawInbound, BusError> {
        let frame_deadline = *self.receive_deadline.get_or_insert(deadline);
        let deadline = deadline.min(frame_deadline);
        let size = loop {
            remaining(deadline)?;
            if let Some(size) = super::connection::frame_size(&self.receive_bytes)? {
                if self.receive_bytes.len() >= size {
                    break size;
                }
            }
            let left = remaining(deadline)?;
            self.stream
                .set_read_timeout(Some(left))
                .map_err(BusError::from_io)?;
            let mut chunk = [0u8; 8192];
            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    return Err(BusError::Disconnected(
                        "broker closed the connection".into(),
                    ))
                }
                Ok(n) => self.receive_bytes.extend_from_slice(&chunk[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::Interrupted
                            | std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    remaining(deadline)?;
                }
                Err(e) => return Err(BusError::from_io(e)),
            }
        };
        let msg = wire::read(&self.receive_bytes[..size])
            .map_err(|e| BusError::Protocol(e.to_string()))?
            .ok_or_else(|| BusError::Protocol("broker empty frame".into()))?;
        self.receive_bytes.drain(..size);
        // Always clear receive_deadline after draining a complete frame so a
        // subsequent pipelined frame starts with a fresh deadline.
        self.receive_deadline = None;
        let root = msg
            .get_root::<cap::envelope::Reader>()
            .map_err(|e| BusError::Protocol(e.to_string()))?;
        match root.which() {
            Ok(cap::envelope::Which::Response(r)) => Ok(RawInbound::Response(decode_response(
                r.map_err(|e| BusError::Protocol(e.to_string()))?,
            ))),
            Ok(cap::envelope::Which::Notify(n)) => {
                let (note, gens) =
                    decode_notify_with_gens(n.map_err(|e| BusError::Protocol(e.to_string()))?)?;
                Ok(RawInbound::Notification(note, gens))
            }
            Ok(cap::envelope::Which::Request(r)) => {
                let r = r.map_err(|e| BusError::Protocol(e.to_string()))?;
                match r.which() {
                    Ok(cap::request::Which::RpcInvoke(i)) => {
                        let i = i.map_err(|e| BusError::Protocol(e.to_string()))?;
                        Ok(RawInbound::Invoke(Invoke {
                            call_id: i.get_call_id(),
                            method: text(i.get_method()),
                            payload: i.get_payload().unwrap_or_default().to_vec(),
                        }))
                    }
                    _ => Err(BusError::Protocol("unexpected inbound request".into())),
                }
            }
            Err(_) => Err(BusError::Protocol("unknown envelope".into())),
        }
    }

    /// Blocking `read`, returning the next notification, buffering nothing else.
    pub fn next_notification(&mut self) -> Result<Notification, BusError> {
        if let Some((n, _)) = self.queued.pop_front() {
            return Ok(n);
        }
        match self.read()? {
            Inbound::Notification(n) => Ok(n),
            Inbound::Response(_) | Inbound::Invoke(_) => {
                self.failed();
                Err(BusError::Protocol(
                    "unexpected message while awaiting a notification".into(),
                ))
            }
        }
    }

    /// Blocking wait for the next notification, interruptible immediately via
    /// `stop_fd` (e.g. an `eventfd` or self-pipe).
    ///
    /// Checks buffered `queued` notifications and `receive_bytes` first; when
    /// idle, blocks indefinitely in `poll(2)` on `[stream, stop_fd]`, returning
    /// `Ok(None)` immediately when `stop_fd` is signaled, or `Ok(Some(n))` once
    /// a notification frame is read.
    ///
    /// Does not silently reconnect on disconnect (a new socket would have no
    /// subscriptions); callers observe `Err(BusError::Disconnected(_))` and
    /// reconnect + re-subscribe explicitly.
    pub fn next_notification_interruptible(
        &mut self,
        stop_fd: RawFd,
    ) -> Result<Option<Notification>, BusError> {
        Ok(self
            .next_notification_interruptible_with_gens(stop_fd)?
            .map(|(n, _)| n))
    }

    pub(crate) fn next_notification_interruptible_with_gens(
        &mut self,
        stop_fd: RawFd,
    ) -> Result<Option<(Notification, FieldGens)>, BusError> {
        if let Some(entry) = self.queued.pop_front() {
            return Ok(Some(entry));
        }
        if !self.connected {
            return Err(BusError::Disconnected("broker disconnected".into()));
        }
        let has_complete = match super::connection::frame_size(&self.receive_bytes) {
            Ok(opt) => opt.is_some_and(|size| self.receive_bytes.len() >= size),
            Err(err) => {
                self.failed();
                return Err(err);
            }
        };
        if !has_complete {
            match super::connection::wait_readable_or_stop(&self.stream, stop_fd) {
                Ok(false) => return Ok(None),
                Ok(true) => {}
                Err(err) => {
                    self.failed();
                    return Err(err);
                }
            }
        }
        match self.read_frame_raw(self.deadline(self.timeout)) {
            Ok(RawInbound::Notification(n, gens)) => Ok(Some((n, gens))),
            Ok(RawInbound::Response(_) | RawInbound::Invoke(_)) => {
                self.failed();
                Err(BusError::Protocol(
                    "unexpected message while awaiting a notification".into(),
                ))
            }
            Err(err) => {
                self.failed();
                Err(err)
            }
        }
    }

    /// Non-blocking check for the next notification.
    ///
    /// Returns any buffered notification immediately; otherwise probes socket
    /// readiness via `poll(fd, POLLIN, 0)`. When readable, reads a single frame
    /// and returns `Ok(Some(n))`; when nothing is pending, returns `Ok(None)`
    /// without blocking.
    pub fn try_next_notification(&mut self) -> Result<Option<Notification>, BusError> {
        Ok(self.try_next_notification_with_gens()?.map(|(n, _)| n))
    }

    pub(crate) fn try_next_notification_with_gens(
        &mut self,
    ) -> Result<Option<(Notification, FieldGens)>, BusError> {
        if let Some(entry) = self.queued.pop_front() {
            return Ok(Some(entry));
        }
        if !self.connected {
            return Err(BusError::Disconnected("broker disconnected".into()));
        }
        let has_complete = match super::connection::frame_size(&self.receive_bytes) {
            Ok(opt) => opt.is_some_and(|size| self.receive_bytes.len() >= size),
            Err(err) => {
                self.failed();
                return Err(err);
            }
        };
        if !has_complete {
            let readable = match super::connection::is_readable(&self.stream) {
                Ok(r) => r,
                Err(err) => {
                    self.failed();
                    return Err(BusError::from_io(err));
                }
            };
            if !readable {
                return Ok(None);
            }
        }
        match self.read_frame_raw(self.deadline(self.timeout)) {
            Ok(RawInbound::Notification(n, gens)) => Ok(Some((n, gens))),
            Ok(RawInbound::Response(_) | RawInbound::Invoke(_)) => {
                self.failed();
                Err(BusError::Protocol(
                    "unexpected message while awaiting a notification".into(),
                ))
            }
            Err(err) => {
                self.failed();
                Err(err)
            }
        }
    }

    /// Blocking read of the next routed `rpcInvoke`, buffering any interleaved
    /// notifications.
    pub fn next_invoke(&mut self) -> Result<Invoke, BusError> {
        loop {
            if let Some(inv) = self.queued_invokes.pop_front() {
                return Ok(inv);
            }
            let deadline = self.deadline(self.timeout);
            self.ensure_connected(deadline)?;
            if self.receive_bytes.is_empty() {
                super::connection::wait_readable(&self.stream, Duration::from_secs(1))?;
            }
            match self.read_frame_raw(self.deadline(self.timeout)) {
                Ok(RawInbound::Invoke(inv)) => return Ok(inv),
                Ok(RawInbound::Notification(n, gens)) => {
                    if self.queued.len() >= 1024 {
                        self.failed();
                        return Err(BusError::Protocol("notification backlog exceeded".into()));
                    }
                    self.queued.push_back((n, gens));
                }
                Ok(RawInbound::Response(_)) => {
                    self.failed();
                    return Err(BusError::Protocol(
                        "unexpected response while awaiting an rpcInvoke".into(),
                    ));
                }
                Err(err) => {
                    self.failed();
                    return Err(err);
                }
            }
        }
    }

    /// Non-blocking check for the next routed `rpcInvoke`.
    ///
    /// Returns any queued invocation immediately; otherwise probes socket
    /// readiness (`poll(fd, POLLIN, 0)`) and reads frames without blocking
    /// when idle. Interleaved notifications are buffered in `queued`.
    pub fn try_next_invoke(&mut self) -> Result<Option<Invoke>, BusError> {
        loop {
            if let Some(inv) = self.queued_invokes.pop_front() {
                return Ok(Some(inv));
            }
            if !self.connected {
                return Err(BusError::Disconnected("broker disconnected".into()));
            }
            let has_complete = match super::connection::frame_size(&self.receive_bytes) {
                Ok(opt) => opt.is_some_and(|size| self.receive_bytes.len() >= size),
                Err(err) => {
                    self.failed();
                    return Err(err);
                }
            };
            if !has_complete {
                let readable = match super::connection::is_readable(&self.stream) {
                    Ok(r) => r,
                    Err(err) => {
                        self.failed();
                        return Err(BusError::from_io(err));
                    }
                };
                if !readable {
                    return Ok(None);
                }
            }
            match self.read_frame_raw(self.deadline(self.timeout)) {
                Ok(RawInbound::Invoke(inv)) => return Ok(Some(inv)),
                Ok(RawInbound::Notification(n, gens)) => {
                    if self.queued.len() >= 1024 {
                        self.failed();
                        return Err(BusError::Protocol("notification backlog exceeded".into()));
                    }
                    self.queued.push_back((n, gens));
                }
                Ok(RawInbound::Response(_)) => {
                    self.failed();
                    return Err(BusError::Protocol(
                        "unexpected response while awaiting an rpcInvoke".into(),
                    ));
                }
                Err(err) => {
                    self.failed();
                    return Err(err);
                }
            }
        }
    }

    fn call<F>(&mut self, f: F) -> Result<Response, BusError>
    where
        F: FnOnce(&mut cap::request::Builder<'_>),
    {
        self.call_for(f, Some(self.timeout))
    }

    fn call_for<F>(&mut self, f: F, timeout: Option<Duration>) -> Result<Response, BusError>
    where
        F: FnOnce(&mut cap::request::Builder<'_>),
    {
        let io_deadline = self.deadline(timeout.unwrap_or(self.timeout));
        self.ensure_connected(io_deadline)?;
        let read_deadline = timeout.map(|t| self.deadline(t));
        let result = self.exchange_with_wait(f, io_deadline, read_deadline);
        if result.is_err() {
            self.failed();
        }
        result
    }

    /// Owned idempotent mutations retain their latest desired value for
    /// reconnect replay. Definite broker rejection is not cached.
    fn owned_call<F>(&mut self, ops: &[Op], f: F) -> Result<Response, BusError>
    where
        F: FnOnce(&mut cap::request::Builder<'_>),
    {
        let at = Instant::now();
        match self.call(f) {
            Ok(response) if !response.ok => Err(BusError::Broker(response.error)),
            Ok(response) => {
                self.remember_ops(ops, at);
                Ok(response)
            }
            Err(error) => {
                self.remember_ops(ops, at);
                Err(error)
            }
        }
    }

    /// Serialize the request once, write it completely before `deadline`, and
    /// read frames until the matching response arrives.
    fn exchange<F>(&mut self, f: F, deadline: Instant) -> Result<Response, BusError>
    where
        F: FnOnce(&mut cap::request::Builder<'_>),
    {
        self.exchange_with_wait(f, deadline, Some(deadline))
    }

    fn exchange_with_wait<F>(
        &mut self,
        f: F,
        write_deadline: Instant,
        read_deadline: Option<Instant>,
    ) -> Result<Response, BusError>
    where
        F: FnOnce(&mut cap::request::Builder<'_>),
    {
        remaining(write_deadline)?;
        let id = self.next_id;
        self.next_id += 1;
        let bytes = wire::encode(|e| {
            let mut request = e.init_request();
            request.set_id(id);
            f(&mut request);
        });
        let mut sent = 0usize;
        while sent < bytes.len() {
            let left = remaining(write_deadline)?;
            self.stream
                .set_write_timeout(Some(left))
                .map_err(BusError::from_io)?;
            match self.stream.write(&bytes[sent..]) {
                Ok(0) => return Err(BusError::Disconnected("broker write returned zero".into())),
                Ok(n) => sent += n,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::Interrupted
                            | std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    remaining(write_deadline)?;
                }
                Err(e) => return Err(BusError::from_io(e)),
            }
        }
        loop {
            let frame = match read_deadline {
                Some(d) => self.read_frame_raw(d)?,
                None => {
                    let has_complete = super::connection::frame_size(&self.receive_bytes)?
                        .is_some_and(|size| self.receive_bytes.len() >= size);
                    if !has_complete {
                        super::connection::wait_readable_indefinite(&self.stream)?;
                    }
                    self.read_frame_raw(self.deadline(self.timeout))?
                }
            };
            match frame {
                RawInbound::Response(r) if r.id == id => return Ok(r),
                RawInbound::Response(_) => {
                    return Err(BusError::Protocol("broker response id mismatch".into()));
                }
                RawInbound::Notification(n, gens) => {
                    if self.queued.len() >= 1024 {
                        return Err(BusError::Protocol("notification backlog exceeded".into()));
                    }
                    self.queued.push_back((n, gens));
                }
                RawInbound::Invoke(invoke) => {
                    if self.queued_invokes.len() >= 128 {
                        return Err(BusError::Protocol("RPC invocation backlog exceeded".into()));
                    }
                    self.queued_invokes.push_back(invoke);
                }
            }
        }
    }

    fn call_ok<F>(&mut self, f: F) -> Result<Response, BusError>
    where
        F: FnOnce(&mut cap::request::Builder<'_>),
    {
        let response = self.call(f)?;
        if response.ok {
            Ok(response)
        } else {
            Err(BusError::Broker(response.error))
        }
    }

    pub fn status(&mut self) -> Result<(bool, u32), BusError> {
        let resp = self.call_ok(|r| r.set_status(()))?;
        match resp.body {
            Body::Status {
                settings_ready,
                seeded_fields,
            } => Ok((settings_ready, seeded_fields)),
            other => Err(BusError::Protocol(format!(
                "unexpected status body: {other:?}"
            ))),
        }
    }

    pub fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError> {
        let resp = self.call_ok(|r| {
            r.reborrow().init_state_get().set_key(key);
        })?;
        match resp.body {
            Body::Hash(h) => Ok(h),
            other => Err(BusError::Protocol(format!("unexpected body: {other:?}"))),
        }
    }

    /// Pipelined read batch (`StateGet` / `SetAll`) in chunked round-trips.
    pub fn read_batch(&mut self, ops: &[ReadOp]) -> Result<Vec<ReadResult>, BusError> {
        const CHUNK_SIZE: usize = 64;
        if ops.is_empty() {
            return Ok(Vec::new());
        }
        let mut results = Vec::with_capacity(ops.len());
        for chunk in ops.chunks(CHUNK_SIZE) {
            let deadline = self.deadline(self.timeout);
            self.ensure_connected(deadline)?;
            let res = self.exchange_read_batch(chunk, deadline);
            match res {
                Ok(mut part) => results.append(&mut part),
                Err(e) => {
                    self.failed();
                    return Err(e);
                }
            }
        }
        Ok(results)
    }

    /// Fetch multiple state hashes in a pipelined batch.
    pub fn state_get_many(&mut self, keys: &[StateKey]) -> Result<Vec<Hash>, BusError> {
        let ops: Vec<ReadOp> = keys.iter().copied().map(ReadOp::StateGet).collect();
        self.read_batch(&ops)?
            .into_iter()
            .map(|r| match r {
                ReadResult::State(h) => Ok(h),
                other => Err(BusError::Protocol(format!(
                    "unexpected batch body: {other:?}"
                ))),
            })
            .collect()
    }

    /// Fetch multiple set member lists in a pipelined batch.
    pub fn set_all_many(&mut self, sets: &[&str]) -> Result<Vec<Vec<String>>, BusError> {
        let ops: Vec<ReadOp> = sets
            .iter()
            .map(|s| ReadOp::SetAll((*s).to_string()))
            .collect();
        self.read_batch(&ops)?
            .into_iter()
            .map(|r| match r {
                ReadResult::Set(members) => Ok(members),
                other => Err(BusError::Protocol(format!(
                    "unexpected batch body: {other:?}"
                ))),
            })
            .collect()
    }

    fn exchange_read_batch(
        &mut self,
        ops: &[ReadOp],
        deadline: Instant,
    ) -> Result<Vec<ReadResult>, BusError> {
        remaining(deadline)?;
        let first_id = self.next_id;
        let mut wire_buf = Vec::with_capacity(ops.len() * 64);
        for op in ops {
            let id = self.next_id;
            self.next_id += 1;
            let frame = wire::encode(|e| {
                let mut request = e.init_request();
                request.set_id(id);
                match op {
                    ReadOp::StateGet(key) => {
                        request.reborrow().init_state_get().set_key(*key);
                    }
                    ReadOp::SetAll(set) => {
                        request.reborrow().init_set_all().set_set(set.as_str());
                    }
                }
            });
            wire_buf.extend_from_slice(&frame);
        }
        let mut sent = 0usize;
        while sent < wire_buf.len() {
            let left = remaining(deadline)?;
            self.stream
                .set_write_timeout(Some(left))
                .map_err(BusError::from_io)?;
            match self.stream.write(&wire_buf[sent..]) {
                Ok(0) => return Err(BusError::Disconnected("broker write returned zero".into())),
                Ok(n) => sent += n,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::Interrupted
                            | std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    remaining(deadline)?;
                }
                Err(e) => return Err(BusError::from_io(e)),
            }
        }
        let mut slots: Vec<Option<ReadResult>> = vec![None; ops.len()];
        let mut received = 0usize;
        while received < ops.len() {
            match self.read_frame_raw(deadline)? {
                RawInbound::Response(r) => {
                    let Some(offset) = r.id.checked_sub(first_id).map(|v| v as usize) else {
                        return Err(BusError::Protocol("broker response id mismatch".into()));
                    };
                    if offset >= ops.len() || slots[offset].is_some() {
                        return Err(BusError::Protocol("broker response id mismatch".into()));
                    }
                    if !r.ok {
                        return Err(BusError::Broker(r.error));
                    }
                    let val = match (&ops[offset], r.body) {
                        (ReadOp::StateGet(_), Body::Hash(h)) => ReadResult::State(h),
                        (ReadOp::SetAll(_), Body::Members(m)) => ReadResult::Set(m),
                        (_, other) => {
                            return Err(BusError::Protocol(format!("unexpected body: {other:?}")));
                        }
                    };
                    slots[offset] = Some(val);
                    received += 1;
                }
                RawInbound::Notification(n, gens) => {
                    if self.queued.len() >= 1024 {
                        return Err(BusError::Protocol("notification backlog exceeded".into()));
                    }
                    self.queued.push_back((n, gens));
                }
                RawInbound::Invoke(invoke) => {
                    if self.queued_invokes.len() >= 128 {
                        return Err(BusError::Protocol("RPC invocation backlog exceeded".into()));
                    }
                    self.queued_invokes.push_back(invoke);
                }
            }
        }
        slots
            .into_iter()
            .map(|slot| slot.ok_or_else(|| BusError::Protocol("missing pipelined response".into())))
            .collect()
    }

    /// `state_get` plus each field's write generation (`Field.generation`).
    pub fn state_get_gen(
        &mut self,
        key: StateKey,
    ) -> Result<(Hash, BTreeMap<String, u64>), BusError> {
        let resp = self.call_ok(|r| r.reborrow().init_state_get().set_key(key))?;
        match resp.body {
            Body::Hash(h) => Ok((h, resp.generations)),
            other => Err(BusError::Protocol(format!("unexpected body: {other:?}"))),
        }
    }

    pub fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, BusError> {
        self.owned_call(&[Op::Push(key, fields.to_vec())], |r| {
            fill_push(r.reborrow().init_state_push(), key, fields);
        })
        .and_then(|resp| match resp.body {
            Body::Changed(c) => Ok(c),
            other => Err(BusError::Protocol(format!("unexpected body: {other:?}"))),
        })
    }

    pub fn seed_if_absent(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<(String, Val)>, BusError> {
        self.call_ok(|r| {
            fill_push(r.reborrow().init_state_seed_if_absent(), key, fields);
        })
        .and_then(|resp| match resp.body {
            Body::Seeded(s) => Ok(s),
            other => Err(BusError::Protocol(format!("unexpected body: {other:?}"))),
        })
    }

    pub fn state_subscribe(&mut self, key: StateKey, field: &str) -> Result<(), BusError> {
        self.remember_subscription(Subscription::State(key, field.into()));
        self.call_ok(|r| {
            let mut k = r.reborrow().init_state_subscribe();
            k.set_key(key);
            k.set_field(field);
        })
        .map(|_| ())
    }

    pub fn state_expire(&mut self, key: StateKey, ttl_ms: u64) -> Result<(), BusError> {
        self.owned_call(&[Op::Expire(key, ttl_ms)], |r| {
            let mut x = r.reborrow().init_state_expire();
            x.set_key(key);
            x.set_ttl_millis(ttl_ms);
        })
        .map(|_| ())
    }

    pub fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError> {
        self.call_ok(|r| {
            let mut q = r.reborrow().init_queue_send();
            q.set_queue(queue);
            q.set_payload(payload);
        })
        .map(|_| ())
    }

    /// Subscribe to [`Notification::QueueReady`] push notifications for `queue`.
    /// If `queue` already holds items, the broker immediately emits `QueueReady`.
    pub fn queue_subscribe(&mut self, queue: &str) -> Result<(), BusError> {
        self.remember_subscription(Subscription::Queue(queue.into()));
        self.call_ok(|r| r.set_queue_subscribe(queue)).map(|_| ())
    }

    pub fn queue_receive(
        &mut self,
        queue: &str,
        deadline_ms: u64,
    ) -> Result<Option<Vec<u8>>, BusError> {
        let (wire_deadline_ms, budget) = if deadline_ms == 0 {
            (0, None)
        } else {
            let clamped = deadline_ms.min(MAX_WAIT_DEADLINE_MS);
            (clamped, Some(Duration::from_millis(clamped) + self.timeout))
        };
        let resp = self.call_for(
            |r| {
                let mut q = r.reborrow().init_queue_receive();
                q.set_queue(queue);
                q.set_deadline_millis(wire_deadline_ms);
                q.set_try_once(false);
            },
            budget,
        )?;
        decode_queue_response(resp)
    }

    /// True non-blocking queue pop (`tryOnce = true`): returns immediately with
    /// `Ok(None)` if `queue` is empty, without registering a broker waiter.
    pub fn queue_try_receive(&mut self, queue: &str) -> Result<Option<Vec<u8>>, BusError> {
        let resp = self.call(|r| {
            let mut q = r.reborrow().init_queue_receive();
            q.set_queue(queue);
            q.set_deadline_millis(0);
            q.set_try_once(true);
        })?;
        decode_queue_response(resp)
    }

    /// Queue a command on behalf of `origin`.
    pub fn queue_send_tagged(
        &mut self,
        queue: &str,
        origin: Origin,
        payload: &[u8],
    ) -> Result<(), BusError> {
        match tag_encode(origin, payload)? {
            Some(tagged) => self.queue_send(queue, &tagged),
            None => self.queue_send(queue, payload),
        }
    }

    /// Receive a command and recover its [`Origin`].
    pub fn queue_receive_tagged(
        &mut self,
        queue: &str,
        deadline_ms: u64,
    ) -> Result<Option<TaggedMessage>, BusError> {
        Ok(self.queue_receive(queue, deadline_ms)?.map(tag_decode))
    }

    /// Non-blocking tagged queue pop (`tryOnce = true`).
    pub fn queue_try_receive_tagged(
        &mut self,
        queue: &str,
    ) -> Result<Option<TaggedMessage>, BusError> {
        Ok(self.queue_try_receive(queue)?.map(tag_decode))
    }

    pub fn topic_publish(
        &mut self,
        topic: &str,
        payload: &[u8],
        max_len: u32,
    ) -> Result<u64, BusError> {
        let resp = self.call_ok(|r| {
            let mut t = r.reborrow().init_topic_publish();
            t.set_topic(topic);
            t.set_payload(payload);
            t.set_max_len(max_len);
        })?;
        match resp.body {
            Body::Seq(s) => Ok(s),
            other => Err(BusError::Protocol(format!("unexpected body: {other:?}"))),
        }
    }

    pub fn topic_subscribe(&mut self, topic: &str, from_seq: u64) -> Result<(), BusError> {
        self.remember_subscription(Subscription::Topic(topic.into()));
        self.call_ok(|r| {
            let mut t = r.reborrow().init_topic_subscribe();
            t.set_topic(topic);
            t.set_from_seq(from_seq);
        })
        .map(|_| ())
    }

    pub fn set_add(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
        self.set_op(true, set, member)
    }

    pub fn set_remove(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
        self.set_op(false, set, member)
    }

    fn set_op(&mut self, add: bool, set: &str, member: &str) -> Result<bool, BusError> {
        let op = if add {
            Op::SetAdd(set.into(), member.into())
        } else {
            Op::SetRemove(set.into(), member.into())
        };
        let resp = self.owned_call(&[op], |r| {
            let mut s = if add {
                r.reborrow().init_set_add()
            } else {
                r.reborrow().init_set_remove()
            };
            s.set_set(set);
            s.set_member(member);
        })?;
        Ok(matches!(resp.body, Body::Changed(c) if !c.is_empty()))
    }

    pub fn set_has(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
        let resp = self.call_ok(|r| {
            let mut s = r.reborrow().init_set_has();
            s.set_set(set);
            s.set_member(member);
        })?;
        match resp.body {
            Body::Has(h) => Ok(h),
            other => Err(BusError::Protocol(format!("unexpected body: {other:?}"))),
        }
    }

    pub fn set_all(&mut self, set: &str) -> Result<Vec<String>, BusError> {
        let resp = self.call_ok(|r| {
            r.reborrow().init_set_all().set_set(set);
        })?;
        match resp.body {
            Body::Members(m) => Ok(m),
            other => Err(BusError::Protocol(format!("unexpected body: {other:?}"))),
        }
    }

    pub fn set_subscribe(&mut self, set: &str) -> Result<(), BusError> {
        self.remember_subscription(Subscription::Set(set.into()));
        self.call_ok(|r| {
            r.reborrow().init_set_subscribe().set_set(set);
        })
        .map(|_| ())
    }

    pub fn fault_raise(&mut self, group: &str, code: &str) -> Result<bool, BusError> {
        self.fault(true, group, code)
    }

    pub fn fault_clear(&mut self, group: &str, code: &str) -> Result<bool, BusError> {
        self.fault(false, group, code)
    }

    fn fault(&mut self, raise: bool, group: &str, code: &str) -> Result<bool, BusError> {
        let op = if raise {
            Op::FaultRaise {
                group: group.into(),
                code: code.into(),
            }
        } else {
            Op::FaultClear {
                group: group.into(),
                code: code.into(),
            }
        };
        let resp = self.owned_call(&[op], |r| {
            let mut f = if raise {
                r.reborrow().init_fault_raise()
            } else {
                r.reborrow().init_fault_clear()
            };
            f.set_code(code);
            f.set_group(group);
        })?;
        Ok(matches!(resp.body, Body::Changed(c) if !c.is_empty()))
    }

    pub fn transaction(&mut self, ops: &[Op]) -> Result<(), BusError> {
        self.owned_call(ops, |r| {
            fill_transaction(r.reborrow().init_transaction(), ops)
        })
        .map(|_| ())
    }

    pub fn rpc_register(&mut self, method: &str) -> Result<(), BusError> {
        self.remember_subscription(Subscription::Rpc(method.into()));
        self.call_ok(|r| r.set_rpc_register(method)).map(|_| ())
    }

    pub fn rpc_call(
        &mut self,
        method: &str,
        payload: &[u8],
        deadline_ms: u64,
    ) -> Result<Vec<u8>, BusError> {
        let (wire_deadline_ms, budget) = if deadline_ms == 0 {
            (0, None)
        } else {
            let clamped = deadline_ms.min(MAX_WAIT_DEADLINE_MS);
            (clamped, Some(Duration::from_millis(clamped) + self.timeout))
        };
        let resp = self.call_for(
            |r| {
                let mut c = r.reborrow().init_rpc_call();
                c.set_method(method);
                c.set_payload(payload);
                c.set_deadline_millis(wire_deadline_ms);
            },
            budget,
        )?;
        if !resp.ok {
            return Err(BusError::Broker(resp.error));
        }
        match resp.body {
            Body::Payload(p) => Ok(p),
            _ => Ok(Vec::new()),
        }
    }

    /// Answer an `rpcInvoke` the broker routed to this connection.
    pub fn rpc_reply(&mut self, call_id: u64, payload: &[u8], error: &str) -> Result<(), BusError> {
        self.call_ok(|r| {
            let mut rep = r.reborrow().init_rpc_reply();
            rep.set_call_id(call_id);
            rep.set_payload(payload);
            rep.set_error(error);
        })
        .map(|_| ())
    }
}

fn decode_queue_response(resp: Response) -> Result<Option<Vec<u8>>, BusError> {
    match resp {
        Response {
            ok: true,
            body: Body::Payload(p),
            ..
        } => Ok(Some(p)),
        Response { ok: false, .. } => Ok(None),
        other => Err(BusError::Protocol(format!(
            "unexpected response: {other:?}"
        ))),
    }
}

#[derive(Clone, PartialEq)]
pub enum Op {
    Push(StateKey, Vec<(String, Val)>),
    SetAdd(String, String),
    SetRemove(String, String),
    TopicPublish(String, Vec<u8>, u32),
    FaultRaise { group: String, code: String },
    FaultClear { group: String, code: String },
    Expire(StateKey, u64),
}

fn fill_push(mut b: cap::push::Builder<'_>, key: StateKey, fields: &[(String, Val)]) {
    b.set_key(key);
    fill_fields(b.init_fields(fields.len() as u32), fields);
}

fn fill_fields(
    mut l: capnp::struct_list::Builder<'_, cap::field::Owned>,
    fields: &[(String, Val)],
) {
    for (i, (name, v)) in fields.iter().enumerate() {
        let mut f = l.reborrow().get(i as u32);
        f.set_name(name.as_str());
        crate::broker::set_val(f.init_value(), v);
    }
}

fn fill_transaction(b: cap::transaction::Builder<'_>, ops: &[Op]) {
    let mut l = b.init_ops(ops.len() as u32);
    for (i, op) in ops.iter().enumerate() {
        let mut o = l.reborrow().get(i as u32);
        match op {
            Op::Push(k, f) => fill_push(o.reborrow().init_push(), *k, f),
            Op::SetAdd(s, m) => {
                let mut x = o.reborrow().init_set_add();
                x.set_set(s);
                x.set_member(m);
            }
            Op::SetRemove(s, m) => {
                let mut x = o.reborrow().init_set_remove();
                x.set_set(s);
                x.set_member(m);
            }
            Op::TopicPublish(t, p, ml) => {
                let mut x = o.reborrow().init_topic_publish();
                x.set_topic(t);
                x.set_payload(p);
                x.set_max_len(*ml);
            }
            Op::FaultRaise { group, code } => {
                let mut x = o.reborrow().init_fault_raise();
                x.set_group(group);
                x.set_code(code);
            }
            Op::FaultClear { group, code } => {
                let mut x = o.reborrow().init_fault_clear();
                x.set_group(group);
                x.set_code(code);
            }
            Op::Expire(k, ttl) => {
                let mut x = o.reborrow().init_expire();
                x.set_key(*k);
                x.set_ttl_millis(*ttl);
            }
        }
    }
}

pub(crate) fn decode_response(r: cap::response::Reader<'_>) -> Response {
    let mut out = Response {
        id: r.get_id(),
        ok: r.get_ok(),
        error: text(r.get_error()),
        body: Body::Empty,
        generations: BTreeMap::new(),
    };
    out.body = match r.which() {
        Ok(cap::response::Which::Empty(())) => Body::Empty,
        Ok(cap::response::Which::Hash(h)) => Body::Hash(
            h.map(|h| decode_hash_gens(h, &mut out.generations))
                .unwrap_or_default(),
        ),
        Ok(cap::response::Which::Changed(c)) => Body::Changed(
            c.map(|l| {
                l.iter()
                    .map(|t| {
                        t.map(|t| t.to_str().unwrap_or_default().to_string())
                            .unwrap_or_default()
                    })
                    .collect()
            })
            .unwrap_or_default(),
        ),
        Ok(cap::response::Which::Members(m)) => Body::Members(
            m.map(|l| {
                l.iter()
                    .map(|t| {
                        t.map(|t| t.to_str().unwrap_or_default().to_string())
                            .unwrap_or_default()
                    })
                    .collect()
            })
            .unwrap_or_default(),
        ),
        Ok(cap::response::Which::Has(b)) => Body::Has(b),
        Ok(cap::response::Which::Payload(p)) => Body::Payload(p.unwrap_or_default().to_vec()),
        Ok(cap::response::Which::Seq(s)) => Body::Seq(s),
        Ok(cap::response::Which::Status(s)) => match s {
            Ok(s) => Body::Status {
                settings_ready: s.get_settings_ready(),
                seeded_fields: s.get_seeded_fields(),
            },
            Err(_) => Body::Empty,
        },
        Ok(cap::response::Which::Seeded(s)) => {
            Body::Seeded(s.map(|l| decode_fields(l)).unwrap_or_default())
        }
        Err(_) => Body::Empty,
    };
    out
}

#[cfg(test)]
pub(crate) fn decode_notify(n: cap::notify::Reader<'_>) -> Result<Notification, BusError> {
    decode_notify_with_gens(n).map(|(note, _)| note)
}

pub(crate) fn decode_notify_with_gens(
    n: cap::notify::Reader<'_>,
) -> Result<(Notification, FieldGens), BusError> {
    match n.which() {
        Ok(cap::notify::Which::StateDelta(d)) => {
            let d = d.map_err(|e| BusError::Protocol(e.to_string()))?;
            let mut gens = FieldGens::new();
            let changed = decode_fields_with_gens(
                d.get_changed()
                    .map_err(|e| BusError::Protocol(e.to_string()))?,
                &mut gens,
            );
            Ok((
                Notification::StateDelta {
                    key: d.get_key().map_err(|e| BusError::Protocol(e.to_string()))?,
                    changed,
                },
                gens,
            ))
        }
        Ok(cap::notify::Which::TopicEntry(t)) => {
            let t = t.map_err(|e| BusError::Protocol(e.to_string()))?;
            Ok((
                Notification::TopicEntry {
                    topic: text(t.get_topic()),
                    seq: t.get_seq(),
                    payload: t.get_payload().unwrap_or_default().to_vec(),
                },
                FieldGens::new(),
            ))
        }
        Ok(cap::notify::Which::SetChange(s)) => {
            let s = s.map_err(|e| BusError::Protocol(e.to_string()))?;
            Ok((
                Notification::SetChange {
                    set: text(s.get_set()),
                    member: text(s.get_member()),
                    added: s.get_added(),
                },
                FieldGens::new(),
            ))
        }
        Ok(cap::notify::Which::QueueReady(q)) => Ok((
            Notification::QueueReady { queue: text(q) },
            FieldGens::new(),
        )),
        // `@1` is reserved/unused on the wire (former `queueItem`); broker never emits it.
        Ok(cap::notify::Which::Reserved1(())) => Err(BusError::Protocol(
            "unexpected reserved notify variant".into(),
        )),
        Err(e) => Err(BusError::Protocol(format!("unknown notify variant: {e}"))),
    }
}

fn decode_hash_gens(h: cap::hash::Reader<'_>, gens: &mut BTreeMap<String, u64>) -> Hash {
    let mut out = Hash::new();
    if let Ok(fields) = h.get_fields() {
        for f in fields.iter() {
            let name = f
                .get_name()
                .map(|t| t.to_str().unwrap_or_default().to_string())
                .unwrap_or_default();
            let v = f.get_value().map(decode_val).unwrap_or(Val::Absent);
            gens.insert(name.clone(), f.get_generation());
            out.insert(name, v);
        }
    }
    out
}

fn decode_fields(l: capnp::struct_list::Reader<'_, cap::field::Owned>) -> Vec<(String, Val)> {
    let mut gens = FieldGens::new();
    decode_fields_with_gens(l, &mut gens)
}

fn decode_fields_with_gens(
    l: capnp::struct_list::Reader<'_, cap::field::Owned>,
    gens: &mut FieldGens,
) -> Vec<(String, Val)> {
    let mut out = Vec::new();
    for f in l.iter() {
        let name = f
            .get_name()
            .map(|t| t.to_str().unwrap_or_default().to_string())
            .unwrap_or_default();
        let v = f.get_value().map(decode_val).unwrap_or(Val::Absent);
        let gen = f.get_generation();
        if gen > 0 {
            gens.insert(name.clone(), gen);
        }
        out.push((name, v));
    }
    out
}

fn decode_val(v: cap::value::Reader<'_>) -> Val {
    match v.which() {
        Ok(cap::value::Which::Absent(())) => Val::Absent,
        Ok(cap::value::Which::Text(t)) => Val::Text(
            t.map(|r| r.to_str().unwrap_or_default().to_string())
                .unwrap_or_default(),
        ),
        Ok(cap::value::Which::Integer(i)) => Val::Int(i),
        Ok(cap::value::Which::Boolean(b)) => Val::Bool(b),
        Ok(cap::value::Which::Floating(f)) => Val::Float(f),
        Err(_) => Val::Absent,
    }
}

fn text(t: capnp::Result<capnp::text::Reader<'_>>) -> String {
    t.map(|r| r.to_str().unwrap_or_default().to_string())
        .unwrap_or_default()
}

fn remaining(deadline: Instant) -> Result<Duration, BusError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or(BusError::Timeout)
}

#[cfg(test)]
#[path = "../tests/unit/client_scheduling_tests.rs"]
mod scheduling_tests;
