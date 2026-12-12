//! Typed Rust client for the scootie bus.

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::broker::{Hash, Val};
use crate::bus_capnp as cap;
use crate::state_keys_capnp::StateKey;
use crate::wire;
use crate::{LocalToken, Origin};

/// Typed error returned by [`Client`] operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusError {
    /// Subscription poll elapsed with no inbound message; the connection is healthy.
    Idle,
    /// An exchange or I/O deadline elapsed.
    Timeout,
    /// The caller's scheduling slice (`set_work_deadline`) ran out before the
    /// exchange completed; the session remains intact.
    WorkBudgetExhausted,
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

    /// The exchange ran out of time (a missed deadline or an exhausted
    /// scheduling slice) rather than failing for another reason.
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout | Self::WorkBudgetExhausted)
    }

    pub fn is_work_budget_exhausted(&self) -> bool {
        matches!(self, Self::WorkBudgetExhausted)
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

    /// Classify a wire-path string error emitted by `Client` or the broker.
    pub fn from_wire_str(s: &str) -> Self {
        match s {
            BROKER_IDLE => Self::Idle,
            WORK_BUDGET_EXHAUSTED => Self::WorkBudgetExhausted,
            EXCHANGE_TIMED_OUT => Self::Timeout,
            "broker closed the connection"
            | "broker reconnect pending"
            | "broker write returned zero" => Self::Disconnected(s.to_string()),
            _ if s.starts_with("unexpected ")
                || s == "unknown envelope"
                || s.starts_with("unknown notify variant:")
                || s.starts_with("invalid broker ")
                || s == "broker empty frame"
                || s == "broker frame exceeds 8MiB"
                || s == "broker response id mismatch"
                || s.ends_with(" backlog exceeded") =>
            {
                Self::Protocol(s.to_string())
            }
            _ if s.contains("Broken pipe")
                || s.contains("Connection reset")
                || s.contains("Connection refused")
                || s.contains("Not connected")
                || s.contains("No such file or directory") =>
            {
                Self::Disconnected(s.to_string())
            }
            _ => Self::Broker(s.to_string()),
        }
    }
}

impl std::fmt::Display for BusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Idle => f.write_str(BROKER_IDLE),
            Self::Timeout => f.write_str(EXCHANGE_TIMED_OUT),
            Self::WorkBudgetExhausted => f.write_str(WORK_BUDGET_EXHAUSTED),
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
    Rpc(String),
}

/// A connection owns publications and registrations, never queued commands.
/// Transport failure makes the current operation uncertain: it is NOT retried.
/// The next operation reconnects and restores only idempotent session state.
const BROKER_IDLE: &str = "broker idle";
const WORK_BUDGET_EXHAUSTED: &str = "broker work budget exhausted";
const EXCHANGE_TIMED_OUT: &str = "broker exchange timed out";

#[derive(Clone)]
enum ExchangePurpose {
    Ordinary,
    Owned(Vec<Op>, Instant),
    QueueReceive(String),
    RestoreOwned(Vec<(Op, Instant)>),
    RestoreSubscription(usize),
    Flush(Vec<(Op, Instant)>),
}

struct PendingExchange {
    id: u64,
    bytes: Vec<u8>,
    sent: usize,
    deadline: Instant,
    purpose: ExchangePurpose,
    fingerprint: Vec<u8>,
}

struct CompletedExchange {
    fingerprint: Vec<u8>,
    purpose: ExchangePurpose,
    response: Response,
    expires: Instant,
    size: usize,
}

pub struct Client {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
    path: std::path::PathBuf,
    connected: bool,
    /// Minted once by [`Client::connect`] after the local socket accepted the
    /// connection; handed out by [`Client::local_token`].
    local: LocalToken,
    retry_at: Instant,
    timeout: Duration,
    generation: u64,
    work_deadline: Option<Instant>,
    in_flight: bool,
    pending_exchange: Option<PendingExchange>,
    receive_bytes: Vec<u8>,
    receive_deadline: Option<Instant>,
    received_queue: VecDeque<(String, Vec<u8>)>,
    completed: VecDeque<CompletedExchange>,
    last_frame_size: usize,
    completed_owned_at: Option<Instant>,
    restoring: bool,
    restore_owned: bool,
    restore_index: usize,
    pending_owned: Vec<(Op, Instant)>,
    next_id: u64,
    queued: Vec<Notification>,
    queued_invokes: VecDeque<Invoke>,
    subscriptions: Vec<Subscription>,
    publications: BTreeMap<u16, (StateKey, Hash)>,
    expiries: BTreeMap<u16, Instant>,
    sets: BTreeMap<(String, String), bool>,
    faults: BTreeMap<(String, String), bool>,
}

const DEFAULT_TIMEOUT: Duration = Duration::from_millis(250);
const RECONNECT_DELAY: Duration = Duration::from_millis(100);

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
fn tag_decode(mut payload: Vec<u8>) -> (Origin, Vec<u8>) {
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
        let reader = BufReader::new(stream.try_clone()?);
        Ok(Client {
            stream,
            reader,
            path: path.to_owned(),
            connected: true,
            // The only minting site of the local seal: this constructor just
            // completed the accept on the local bus socket.
            local: LocalToken { _private: () },
            retry_at: Instant::now(),
            timeout: DEFAULT_TIMEOUT,
            generation: 1,
            work_deadline: None,
            in_flight: false,
            pending_exchange: None,
            receive_bytes: Vec::new(),
            receive_deadline: None,
            received_queue: VecDeque::new(),
            completed: VecDeque::new(),
            last_frame_size: 0,
            completed_owned_at: None,
            restoring: false,
            restore_owned: false,
            restore_index: 0,
            pending_owned: Vec::new(),
            next_id: 1,
            queued: Vec::new(),
            queued_invokes: VecDeque::new(),
            subscriptions: Vec::new(),
            publications: BTreeMap::new(),
            expiries: BTreeMap::new(),
            sets: BTreeMap::new(),
            faults: BTreeMap::new(),
        })
    }

    /// Bound an entire ordinary exchange, including session restoration. Hardware
    /// loops should select a smaller budget; retries while offline fail fast.
    pub fn set_io_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout.max(Duration::from_millis(1));
    }

    /// Bound all bus work in one hardware-loop pass. Expiry before sending
    /// any request leaves a healthy session intact; pending owned state is
    /// coalesced and flushed when a later pass has budget again.
    pub fn set_work_deadline(&mut self, deadline: Option<Instant>) {
        self.work_deadline = deadline;
    }

    fn deadline(&self, timeout: Duration) -> Instant {
        Instant::now() + timeout
    }

    fn work_remaining(&self, deadline: Instant) -> Result<Duration, BusError> {
        let hard = remaining(deadline)?;
        match self.work_deadline {
            Some(work) => work
                .checked_duration_since(Instant::now())
                .filter(|left| !left.is_zero())
                .map(|left| left.min(hard))
                .ok_or(BusError::WorkBudgetExhausted),
            None => Ok(hard),
        }
    }

    fn fail_exchange_if_needed(&mut self, result: &Result<Response, BusError>) {
        if self.in_flight
            && result
                .as_ref()
                .is_err_and(|e| !e.is_work_budget_exhausted())
        {
            self.failed();
        }
    }

    /// A scheduling slice ended with one request still awaiting completion.
    /// Resume the same logical work step next pass, after hardware timers.
    pub fn work_pending(&self) -> bool {
        self.pending_exchange.is_some()
    }

    pub fn is_work_budget_exhausted(error: &str) -> bool {
        error == WORK_BUDGET_EXHAUSTED
    }

    /// The exchange ran out of time (a missed deadline or an exhausted
    /// scheduling slice) rather than failing for another reason.
    pub fn is_timeout(error: &str) -> bool {
        error == EXCHANGE_TIMED_OUT || error == WORK_BUDGET_EXHAUSTED
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The seal of this client's accepted local bus connection.
    ///
    /// Only [`Client::connect`] mints the underlying [`LocalToken`]; this
    /// method hands it to its sole consumer, `scootie_access::Principal::local`
    /// (which is the only way to obtain `Path::Local`). A caller that never
    /// connected to the local socket has no `Client` to ask.
    pub fn local_token(&self) -> LocalToken {
        LocalToken {
            _private: self.local._private,
        }
    }

    /// A dedicated RPC reader has taken ownership of this registration.
    /// Do not steal it back when the former connection is restored.
    pub fn forget_rpc_registration(&mut self, method: &str) {
        self.subscriptions
            .retain(|s| !matches!(s, Subscription::Rpc(m) if m == method));
    }

    fn failed(&mut self) {
        if self.connected {
            log::warn!("bus connection lost; scheduling reconnect");
        }
        self.connected = false;
        self.pending_exchange = None;
        self.receive_bytes.clear();
        self.receive_deadline = None;
        self.completed.clear();
        self.in_flight = false;
        self.retry_at = Instant::now() + RECONNECT_DELAY;
        self.queued.clear();
        self.queued_invokes.clear();
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }

    fn ensure_connected(&mut self, deadline: Instant) -> Result<(), BusError> {
        self.work_remaining(deadline)?;
        if self.connected {
            self.settle_pending(deadline)?;
            return if self.restoring {
                self.restore_session(deadline)
            } else {
                Ok(())
            };
        }
        if Instant::now() < self.retry_at {
            return Err(BusError::Disconnected("broker reconnect pending".into()));
        }
        let stream = match super::connection::connect(&self.path, self.work_remaining(deadline)?) {
            Ok(s) => s,
            Err(e) => {
                self.retry_at = Instant::now() + RECONNECT_DELAY;
                return Err(BusError::from_io(e));
            }
        };
        self.reader = BufReader::new(stream.try_clone().map_err(BusError::from_io)?);
        self.stream = stream;
        self.connected = true;
        self.generation = self.generation.wrapping_add(1);
        self.restoring = true;
        self.restore_owned = true;
        self.restore_index = 0;
        // Pre-reconnect pending proofs were already made conservative in the
        // ownership cache. Fresh intents queued during restoration survive.
        self.pending_owned.clear();
        self.restore_session(deadline)
    }

    fn restore_session(&mut self, deadline: Instant) -> Result<(), BusError> {
        let result = self.restore(deadline);
        // A pass may end between complete restoration requests. Continue
        // from that point next pass instead of throwing away a healthy fd.
        if result
            .as_ref()
            .is_err_and(|e| !e.is_work_budget_exhausted())
            && self.in_flight
        {
            self.failed();
        }
        result
    }

    fn restore(&mut self, deadline: Instant) -> Result<(), BusError> {
        if self.restore_owned {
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
                    ExchangePurpose::RestoreOwned(self.pending_owned.clone()),
                )?;
                if !resp.ok {
                    return Err(BusError::Broker(resp.error));
                }
            }
            // The ownership cache includes skipped intents, with freshness
            // proofs invalidated by remember_push. Never restore pending raw OFF
            // proof after reconnect on top of that conservative cache.
            self.clear_pending(&ops);
            self.restore_owned = false;
        }
        while self.restore_index < self.subscriptions.len() {
            let sub = self.subscriptions[self.restore_index].clone();
            let resp = self.exchange(
                |r| match &sub {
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
                    Subscription::Rpc(method) => r.set_rpc_register(method),
                },
                deadline,
                ExchangePurpose::RestoreSubscription(self.restore_index),
            )?;
            if !resp.ok {
                return Err(BusError::Broker(resp.error));
            }
            self.restore_index += 1;
        }
        self.restoring = false;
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
            // A fresh write starts a new hash lifetime. Deferred fields and
            // expiry from the old lifetime must not resurrect stale state or
            // delete the new hash when a later query flushes pending work.
            self.pending_owned.retain(|(op, _)| {
                !matches!(op,
                Op::Push(old, _) | Op::Expire(old, _) if *old == key)
            });
        }
        let entry = self
            .publications
            .entry(key as u16)
            .or_insert_with(|| (key, Hash::new()));
        for (k, v) in fields {
            // An OFF proof is valid only in the current observed session. A
            // broker reconnect must wait for the battery owner to re-confirm it.
            let value = if matches!(key, StateKey::Battery0 | StateKey::Battery1)
                && k == "power-confirmed-off"
            {
                Val::Bool(false)
            } else {
                v.clone()
            };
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
                    self.expiries
                        .insert(*k as u16, at + Duration::from_millis(*ms));
                }
                Op::TopicPublish(..) => {}
            }
        }
    }

    /// Read one message, anything the broker sends.
    pub fn read(&mut self) -> Result<Inbound, BusError> {
        let deadline = self.deadline(self.timeout);
        self.work_remaining(deadline)?;
        self.ensure_connected(deadline)?;
        if let Some(invoke) = self.queued_invokes.pop_front() {
            return Ok(Inbound::Invoke(invoke));
        }
        if !self.queued.is_empty() {
            return Ok(Inbound::Notification(self.queued.remove(0)));
        }
        self.flush_pending(deadline)?;
        if let Some(invoke) = self.queued_invokes.pop_front() {
            return Ok(Inbound::Invoke(invoke));
        }
        if !self.queued.is_empty() {
            return Ok(Inbound::Notification(self.queued.remove(0)));
        }
        // Idle subscriptions may wait indefinitely without creating a false
        // disconnect. Once any bytes arrive, the whole frame has a deadline.
        if self.receive_bytes.is_empty() && self.reader.buffer().is_empty() {
            let wait = match self.work_deadline {
                Some(work) => work
                    .checked_duration_since(Instant::now())
                    .filter(|left| !left.is_zero())
                    .ok_or(BusError::WorkBudgetExhausted)?
                    .min(Duration::from_secs(1)),
                None => Duration::from_secs(1),
            };
            super::connection::wait_readable(&self.stream, wait)?;
        }
        let result = self.read_frame(self.deadline(self.timeout));
        if result
            .as_ref()
            .is_err_and(|e| !e.is_work_budget_exhausted())
        {
            self.failed();
        }
        result
    }

    fn read_frame(&mut self, deadline: Instant) -> Result<Inbound, BusError> {
        let frame_deadline = *self.receive_deadline.get_or_insert(deadline);
        let deadline = deadline.min(frame_deadline);
        let size = loop {
            self.work_remaining(deadline)?;
            if let Some(size) = super::connection::frame_size(&self.receive_bytes)? {
                if self.receive_bytes.len() >= size {
                    break size;
                }
            }
            let left = self.work_remaining(deadline)?;
            self.reader
                .get_ref()
                .set_read_timeout(Some(left))
                .map_err(BusError::from_io)?;
            let mut chunk = [0u8; 8192];
            match self.reader.read(&mut chunk) {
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
                    self.work_remaining(deadline)?;
                }
                Err(e) => return Err(BusError::from_io(e)),
            }
        };
        let msg = wire::read(&self.receive_bytes[..size])
            .map_err(|e| BusError::Protocol(e.to_string()))?
            .ok_or_else(|| BusError::Protocol("broker empty frame".into()))?;
        self.receive_bytes.drain(..size);
        self.last_frame_size = size;
        if self.receive_bytes.is_empty() {
            self.receive_deadline = None;
        }
        let root = msg
            .get_root::<cap::envelope::Reader>()
            .map_err(|e| BusError::Protocol(e.to_string()))?;
        match root.which() {
            Ok(cap::envelope::Which::Response(r)) => Ok(Inbound::Response(decode_response(
                r.map_err(|e| BusError::Protocol(e.to_string()))?,
            ))),
            Ok(cap::envelope::Which::Notify(n)) => Ok(Inbound::Notification(decode_notify(
                n.map_err(|e| BusError::Protocol(e.to_string()))?,
            )?)),
            Ok(cap::envelope::Which::Request(r)) => {
                let r = r.map_err(|e| BusError::Protocol(e.to_string()))?;
                match r.which() {
                    Ok(cap::request::Which::RpcInvoke(i)) => {
                        let i = i.map_err(|e| BusError::Protocol(e.to_string()))?;
                        Ok(Inbound::Invoke(Invoke {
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
        if !self.queued.is_empty() {
            return Ok(self.queued.remove(0));
        }
        match self.read()? {
            Inbound::Notification(n) => Ok(n),
            Inbound::Response(_) | Inbound::Invoke(_) => Err(BusError::Protocol(
                "unexpected message while awaiting a notification".into(),
            )),
        }
    }

    /// Blocking wait for the next notification, interruptible immediately via
    /// `stop_fd` (e.g. an `eventfd` or self-pipe).
    ///
    /// Checks buffered `queued` notifications, partial/complete `receive_bytes`,
    /// and `reader.buffer()` first; when idle, blocks indefinitely in `poll(2)`
    /// on `[stream, stop_fd]`, returning `Ok(None)` immediately when `stop_fd`
    /// is signaled, or `Ok(Some(n))` once a notification frame is read.
    pub fn next_notification_interruptible(
        &mut self,
        stop_fd: std::os::fd::RawFd,
    ) -> Result<Option<Notification>, BusError> {
        if !self.queued.is_empty() {
            return Ok(Some(self.queued.remove(0)));
        }
        if !self.connected {
            return Err(BusError::Disconnected("broker disconnected".into()));
        }
        let has_complete = super::connection::frame_size(&self.receive_bytes)?
            .is_some_and(|size| self.receive_bytes.len() >= size);
        if !has_complete
            && self.reader.buffer().is_empty()
            && !super::connection::wait_readable_or_stop(&self.stream, stop_fd)?
        {
            return Ok(None);
        }
        match self.read_frame(self.deadline(self.timeout)) {
            Ok(Inbound::Notification(n)) => Ok(Some(n)),
            Ok(Inbound::Response(_) | Inbound::Invoke(_)) => Err(BusError::Protocol(
                "unexpected message while awaiting a notification".into(),
            )),
            Err(err) => {
                if !err.is_work_budget_exhausted() {
                    self.failed();
                }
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
        if !self.queued.is_empty() {
            return Ok(Some(self.queued.remove(0)));
        }
        if !self.connected {
            return Err(BusError::Disconnected("broker disconnected".into()));
        }
        let has_complete = super::connection::frame_size(&self.receive_bytes)?
            .is_some_and(|size| self.receive_bytes.len() >= size);
        if !has_complete && self.reader.buffer().is_empty() {
            let readable =
                super::connection::is_readable(&self.stream).map_err(BusError::from_io)?;
            if !readable {
                return Ok(None);
            }
        }
        match self.read_frame(self.deadline(self.timeout)) {
            Ok(Inbound::Notification(n)) => Ok(Some(n)),
            Ok(Inbound::Response(_) | Inbound::Invoke(_)) => Err(BusError::Protocol(
                "unexpected message while awaiting a notification".into(),
            )),
            Err(err) => {
                if !err.is_work_budget_exhausted() {
                    self.failed();
                }
                Err(err)
            }
        }
    }

    fn call<F>(&mut self, f: F) -> Result<Response, BusError>
    where
        F: FnOnce(&mut cap::request::Builder<'_>),
    {
        self.call_for(f, self.timeout)
    }

    fn call_for<F>(&mut self, f: F, timeout: Duration) -> Result<Response, BusError>
    where
        F: FnOnce(&mut cap::request::Builder<'_>),
    {
        self.call_for_inner(f, timeout, true, ExchangePurpose::Ordinary)
    }

    fn call_for_inner<F>(
        &mut self,
        f: F,
        timeout: Duration,
        flush: bool,
        purpose: ExchangePurpose,
    ) -> Result<Response, BusError>
    where
        F: FnOnce(&mut cap::request::Builder<'_>),
    {
        let deadline = self.deadline(timeout);
        self.work_remaining(deadline)?;
        self.ensure_connected(deadline)?;
        if flush {
            self.flush_pending(deadline)?;
        }
        let result = self.exchange(f, deadline, purpose);
        if result
            .as_ref()
            .is_err_and(|e| !e.is_work_budget_exhausted())
            && self.in_flight
        {
            self.failed();
        }
        result
    }

    /// Owned idempotent mutations retain their latest desired value after a
    /// skipped/uncertain exchange. Definite broker rejection is not cached.
    fn owned_call<F>(&mut self, ops: &[Op], f: F) -> Result<Response, BusError>
    where
        F: FnOnce(&mut cap::request::Builder<'_>),
    {
        self.completed.retain(|done| match &done.purpose {
            ExchangePurpose::Owned(old, _) => !ops
                .iter()
                .any(|a| old.iter().any(|b| a != b && ops_overlap(a, b))),
            _ => true,
        });
        self.completed_owned_at = None;
        let at = self
            .pending_exchange
            .as_ref()
            .and_then(|pending| match &pending.purpose {
                ExchangePurpose::Owned(old, at)
                    if old == ops
                        && !self.pending_owned.iter().any(|(new, new_at)| {
                            new_at != at && old.iter().any(|op| ops_overlap(op, new))
                        }) =>
                {
                    Some(*at)
                }
                _ => None,
            })
            .unwrap_or_else(Instant::now);
        let result = self.call_for_inner(
            f,
            self.timeout,
            false,
            ExchangePurpose::Owned(ops.to_vec(), at),
        );
        let at = self.completed_owned_at.take().unwrap_or(at);
        match result {
            Ok(response) if !response.ok => Err(BusError::Broker(response.error)),
            Ok(response) => {
                self.remember_ops(ops, at);
                self.clear_pending(ops);
                Ok(response)
            }
            Err(error) => {
                self.remember_ops(ops, at);
                self.clear_pending(ops);
                for op in ops {
                    match op {
                        Op::Push(key, _) if *key == StateKey::Settings => {}
                        Op::Push(..)
                        | Op::SetAdd(..)
                        | Op::SetRemove(..)
                        | Op::FaultRaise { .. }
                        | Op::FaultClear { .. }
                        | Op::Expire(..) => self.pending_owned.push((op.clone(), at)),
                        Op::TopicPublish(..) => {}
                    }
                }
                Err(error)
            }
        }
    }

    /// Remove overridden fields/actions. A newer successful write must never
    /// be overwritten later by a deferred earlier write.
    fn clear_pending(&mut self, acknowledged: &[Op]) {
        for ack in acknowledged {
            self.pending_owned
                .retain_mut(|(pending, _)| match (&mut *pending, ack) {
                    (Op::Push(pk, pf), Op::Push(ak, af)) if pk == ak => {
                        pf.retain(|(name, _)| !af.iter().any(|(other, _)| other == name));
                        !pf.is_empty()
                    }
                    (
                        Op::SetAdd(ps, pm) | Op::SetRemove(ps, pm),
                        Op::SetAdd(as_, am) | Op::SetRemove(as_, am),
                    ) => ps != as_ || pm != am,
                    (
                        Op::FaultRaise {
                            group: pg,
                            code: pc,
                        }
                        | Op::FaultClear {
                            group: pg,
                            code: pc,
                        },
                        Op::FaultRaise {
                            group: ag,
                            code: ac,
                        }
                        | Op::FaultClear {
                            group: ag,
                            code: ac,
                        },
                    ) => pg != ag || pc != ac,
                    (Op::Expire(pk, _), Op::Expire(ak, _)) => pk != ak,
                    _ => true,
                });
        }
    }

    fn flush_pending(&mut self, deadline: Instant) -> Result<(), BusError> {
        if self.pending_owned.is_empty() {
            return Ok(());
        }
        let now = Instant::now();
        let acknowledged = self.pending_owned.clone();
        let mut ops: Vec<Op> = acknowledged.iter().map(|(op, _)| op.clone()).collect();
        ops.retain(|op| !matches!(op, Op::Push(key,_) if self.expiries.get(&(*key as u16)).is_some_and(|expires| *expires <= now)));
        for op in &mut ops {
            if let Op::Expire(key, ttl) = op {
                if let Some(expires) = self.expiries.get(&(*key as u16)) {
                    *ttl = expires.saturating_duration_since(now).as_millis().max(1) as u64;
                }
            }
        }
        if ops.is_empty() {
            self.pending_owned.clear();
            return Ok(());
        }
        let result = self.exchange(
            |r| fill_transaction(r.reborrow().init_transaction(), &ops),
            deadline,
            ExchangePurpose::Flush(acknowledged),
        );
        match result {
            Ok(response) => {
                // An acknowledged transaction (including definite rejection)
                // is complete and cannot corrupt framing on this connection.
                self.pending_owned.clear();
                if response.ok {
                    Ok(())
                } else {
                    Err(BusError::Broker(response.error))
                }
            }
            Err(error) => {
                if self.in_flight && !error.is_work_budget_exhausted() {
                    self.failed();
                }
                Err(error)
            }
        }
    }

    fn exchange<F>(
        &mut self,
        f: F,
        deadline: Instant,
        purpose: ExchangePurpose,
    ) -> Result<Response, BusError>
    where
        F: FnOnce(&mut cap::request::Builder<'_>),
    {
        self.settle_pending(deadline)?;
        self.work_remaining(deadline)?;
        let mut builder = capnp::message::Builder::new_default();
        {
            let mut request = builder.init_root::<cap::envelope::Builder>().init_request();
            request.set_id(0);
            f(&mut request);
        }
        let mut fingerprint = Vec::new();
        capnp::serialize::write_message(&mut fingerprint, &builder)
            .map_err(|e| BusError::Protocol(e.to_string()))?;
        self.completed.retain(|done| done.expires > Instant::now());
        if let Some(index) = self
            .completed
            .iter()
            .position(|done| done.fingerprint == fingerprint)
        {
            let done = self.completed.remove(index).unwrap();
            if let ExchangePurpose::Owned(_, at) = done.purpose {
                self.completed_owned_at = Some(at);
            }
            return Ok(done.response);
        }
        if let ExchangePurpose::Owned(ops, _) = &purpose {
            self.completed.retain(|done| match &done.purpose {
                ExchangePurpose::Owned(old, _) => {
                    !ops.iter().any(|a| old.iter().any(|b| ops_overlap(a, b)))
                }
                _ => true,
            });
        }
        let id = self.next_id;
        self.next_id += 1;
        // Keep the normalized operation separately; only its wire copy gets
        // the unique transaction ID. No side effect is resent on a later pass.
        let root = builder
            .get_root::<cap::envelope::Builder>()
            .map_err(|e| BusError::Protocol(e.to_string()))?;
        let cap::envelope::Which::Request(request) = root
            .which()
            .map_err(|e| BusError::Protocol(e.to_string()))?
        else {
            unreachable!()
        };
        request
            .map_err(|e| BusError::Protocol(e.to_string()))?
            .set_id(id);
        let mut bytes = Vec::new();
        capnp::serialize::write_message(&mut bytes, &builder)
            .map_err(|e| BusError::Protocol(e.to_string()))?;
        self.pending_exchange = Some(PendingExchange {
            id,
            bytes,
            sent: 0,
            deadline,
            purpose,
            fingerprint,
        });
        let result = self.drive_pending(deadline);
        if result
            .as_ref()
            .is_err_and(BusError::is_work_budget_exhausted)
            && self.pending_exchange.as_ref().is_some_and(|p| p.sent == 0)
        {
            // Nothing was transmitted; do not send this operation later.
            self.pending_exchange = None;
            self.in_flight = false;
        }
        result
    }

    fn drive_pending(&mut self, caller_deadline: Instant) -> Result<Response, BusError> {
        let (id, deadline) = {
            let pending = self.pending_exchange.as_ref().expect("pending exchange");
            (pending.id, pending.deadline.min(caller_deadline))
        };
        remaining(deadline)?;
        loop {
            let pending = self.pending_exchange.as_ref().unwrap();
            if pending.sent == pending.bytes.len() {
                break;
            }
            let left = self.work_remaining(deadline)?;
            self.stream
                .set_write_timeout(Some(left))
                .map_err(BusError::from_io)?;
            let pending = self.pending_exchange.as_mut().unwrap();
            self.in_flight = true;
            match self.stream.write(&pending.bytes[pending.sent..]) {
                Ok(0) => return Err(BusError::Disconnected("broker write returned zero".into())),
                Ok(n) => pending.sent += n,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::Interrupted
                            | std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    self.work_remaining(deadline)?;
                }
                Err(e) => return Err(BusError::from_io(e)),
            }
        }
        loop {
            match self.read_frame(deadline)? {
                Inbound::Response(r) if r.id == id => {
                    self.pending_exchange = None;
                    self.in_flight = false;
                    return Ok(r);
                }
                Inbound::Response(_) => {
                    return Err(BusError::Protocol("broker response id mismatch".into()));
                }
                Inbound::Notification(n) => {
                    if self.queued.len() >= 1024 {
                        return Err(BusError::Protocol("notification backlog exceeded".into()));
                    }
                    self.queued.push(n);
                }
                Inbound::Invoke(invoke) => {
                    if self.queued_invokes.len() >= 128 {
                        return Err(BusError::Protocol("RPC invocation backlog exceeded".into()));
                    }
                    self.queued_invokes.push_back(invoke);
                }
            }
        }
    }

    fn settle_pending(&mut self, deadline: Instant) -> Result<(), BusError> {
        let Some(pending) = self.pending_exchange.as_ref() else {
            return Ok(());
        };
        let purpose = pending.purpose.clone();
        let fingerprint = pending.fingerprint.clone();
        let hard_deadline = pending.deadline;
        let result = self.drive_pending(deadline);
        self.fail_exchange_if_needed(&result);
        let response = result?;
        let overridden = match &purpose {
            ExchangePurpose::Owned(old, at) => old.iter().any(|a| {
                self.pending_owned
                    .iter()
                    .any(|(b, new_at)| (a != b || at != new_at) && ops_overlap(a, b))
            }),
            _ => false,
        };
        if let Some(expires) =
            completion_expiry(&purpose, &fingerprint, hard_deadline).filter(|_| !overridden)
        {
            let size = fingerprint.len() + self.last_frame_size;
            if size <= 8 * 1024 * 1024 {
                while self.completed.len() >= 32
                    || self.completed.iter().map(|c| c.size).sum::<usize>() + size > 8 * 1024 * 1024
                {
                    self.completed.pop_front();
                }
                self.completed.push_back(CompletedExchange {
                    fingerprint,
                    purpose: purpose.clone(),
                    response: response.clone(),
                    expires,
                    size,
                });
            }
        }
        match purpose {
            ExchangePurpose::QueueReceive(queue) if response.ok => {
                if let Body::Payload(payload) = response.body {
                    self.received_queue.push_back((queue, payload));
                }
            }
            ExchangePurpose::Owned(ops, at) => {
                // A newer equal-valued intent is still newer work. Protect it
                // before discarding the old tentative ownership on rejection.
                let current = self.without_newer_intents(&ops, at);
                self.clear_pending_exact(
                    &ops.iter().cloned().map(|op| (op, at)).collect::<Vec<_>>(),
                );
                if !response.ok {
                    self.forget_rejected(&current, at);
                }
            }
            ExchangePurpose::RestoreOwned(ops) => {
                if !response.ok {
                    return Err(BusError::Broker(response.error));
                }
                self.clear_pending_exact(&ops);
                self.restore_owned = false;
            }
            ExchangePurpose::RestoreSubscription(index) => {
                if !response.ok {
                    return Err(BusError::Broker(response.error));
                }
                self.restore_index = self.restore_index.max(index + 1);
            }
            ExchangePurpose::Flush(ops) => {
                self.clear_pending_exact(&ops);
                if !response.ok {
                    return Err(BusError::Broker(response.error));
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn without_newer_intents(&self, ops: &[Op], at: Instant) -> Vec<Op> {
        ops.iter().filter_map(|op| {
            let mut current = op.clone();
            if let Op::Push(key, fields) = &mut current {
                fields.retain(|(name, _)| !self.pending_owned.iter().any(|(new, new_at)| {
                    *new_at != at && matches!(new, Op::Push(other, newer) if other == key && newer.iter().any(|(field, _)| field == name))
                }));
                if fields.is_empty() { return None; }
            } else if self.pending_owned.iter().any(|(new, new_at)| *new_at != at && ops_overlap(op, new)) {
                return None;
            }
            Some(current)
        }).collect()
    }

    fn forget_rejected(&mut self, ops: &[Op], at: Instant) {
        // A soft yield tentatively remembered desired ownership. A later
        // definite rejection must not turn it into a reconnect replay; forget
        // only values still matching that rejected intent, keeping newer work.
        for op in ops {
            match op {
                Op::Push(key, fields) => {
                    if let Some((_, cached)) = self.publications.get_mut(&(*key as u16)) {
                        for (name, value) in fields {
                            if cached.get(name) == Some(value) {
                                cached.remove(name);
                            }
                        }
                    }
                }
                Op::SetAdd(set, member) | Op::SetRemove(set, member) => {
                    let key = (set.clone(), member.clone());
                    if self.sets.get(&key) == Some(&matches!(op, Op::SetAdd(..))) {
                        self.sets.remove(&key);
                    }
                }
                Op::FaultRaise { group, code } | Op::FaultClear { group, code } => {
                    let key = (group.clone(), code.clone());
                    let raise = matches!(op, Op::FaultRaise { .. });
                    if self.faults.get(&key) == Some(&raise) {
                        self.faults.remove(&key);
                    }
                }
                Op::Expire(key, ttl) => {
                    let key = *key as u16;
                    if self.expiries.get(&key) == Some(&(at + Duration::from_millis(*ttl))) {
                        self.expiries.remove(&key);
                    }
                }
                _ => {}
            }
        }
        self.publications
            .retain(|_, (_, fields)| !fields.is_empty());
    }

    fn clear_pending_exact(&mut self, acknowledged: &[(Op, Instant)]) {
        self.pending_owned.retain_mut(|(pending, pending_at)| {
            if let Op::Push(key, fields) = pending {
                for (ack, ack_at) in acknowledged {
                    if pending_at != ack_at {
                        continue;
                    }
                    if let Op::Push(ack_key, ack_fields) = ack {
                        if key == ack_key {
                            fields.retain(|field| !ack_fields.contains(field));
                        }
                    }
                }
                !fields.is_empty()
            } else {
                !acknowledged
                    .iter()
                    .any(|(ack, at)| ack == pending && at == pending_at)
            }
        });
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

    /// `state_get` plus each field's write generation (`Field.generation`).
    ///
    /// The generation advances on every accepted write, including a write of
    /// the same value, so a polling consumer can tell two identical
    /// back-to-back writes apart. `state_get` keeps its shape for the callers
    /// that only read values.
    pub fn state_get_gen(
        &mut self,
        key: StateKey,
    ) -> Result<(Hash, std::collections::BTreeMap<String, u64>), BusError> {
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

    pub fn queue_receive(
        &mut self,
        queue: &str,
        deadline_ms: u64,
    ) -> Result<Option<Vec<u8>>, BusError> {
        let budget = Duration::from_millis(deadline_ms.min(60_000)) + self.timeout;
        let deadline = self.deadline(budget);
        self.work_remaining(deadline)?;
        self.ensure_connected(deadline)?;
        if let Some(index) = self
            .received_queue
            .iter()
            .position(|(name, _)| name == queue)
        {
            return Ok(Some(self.received_queue.remove(index).unwrap().1));
        }
        if self.received_queue.len() >= 128 {
            return Err(BusError::Protocol(
                "unconsumed queue replies backlog exceeded".into(),
            ));
        }
        self.flush_pending(deadline)?;
        let result = self.exchange(
            |r| {
                let mut q = r.reborrow().init_queue_receive();
                q.set_queue(queue);
                q.set_deadline_millis(deadline_ms);
            },
            deadline,
            ExchangePurpose::QueueReceive(queue.to_string()),
        );
        self.fail_exchange_if_needed(&result);
        let resp = result?;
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

    /// Queue a command on behalf of `origin`.
    ///
    /// [`Origin::Local`] is byte-identical to [`Client::queue_send`]; a remote
    /// origin prepends `[tag][scopes: u16 LE]` to the verb. A remote role with
    /// no on-wire tag, or an empty verb (which no receiver could decode back),
    /// is rejected rather than emitted.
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

    /// Receive a command and recover its [`Origin`]. An untagged or
    /// undecodable payload is returned as [`Origin::Local`] with its bytes
    /// untouched.
    pub fn queue_receive_tagged(
        &mut self,
        queue: &str,
        deadline_ms: u64,
    ) -> Result<Option<(Origin, Vec<u8>)>, BusError> {
        Ok(self.queue_receive(queue, deadline_ms)?.map(tag_decode))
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

    pub fn fault_raise(&mut self, group: &str, code: &str, _desc: &str) -> Result<bool, BusError> {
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
        let budget = Duration::from_millis(deadline_ms.min(60_000)) + self.timeout;
        let resp = self.call_for(
            |r| {
                let mut c = r.reborrow().init_rpc_call();
                c.set_method(method);
                c.set_payload(payload);
                c.set_deadline_millis(deadline_ms);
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

pub(crate) fn decode_notify(n: cap::notify::Reader<'_>) -> Result<Notification, BusError> {
    match n.which() {
        Ok(cap::notify::Which::StateDelta(d)) => {
            let d = d.map_err(|e| BusError::Protocol(e.to_string()))?;
            Ok(Notification::StateDelta {
                key: d.get_key().map_err(|e| BusError::Protocol(e.to_string()))?,
                changed: decode_fields(
                    d.get_changed()
                        .map_err(|e| BusError::Protocol(e.to_string()))?,
                ),
            })
        }
        Ok(cap::notify::Which::TopicEntry(t)) => {
            let t = t.map_err(|e| BusError::Protocol(e.to_string()))?;
            Ok(Notification::TopicEntry {
                topic: text(t.get_topic()),
                seq: t.get_seq(),
                payload: t.get_payload().unwrap_or_default().to_vec(),
            })
        }
        Ok(cap::notify::Which::SetChange(s)) => {
            let s = s.map_err(|e| BusError::Protocol(e.to_string()))?;
            Ok(Notification::SetChange {
                set: text(s.get_set()),
                member: text(s.get_member()),
                added: s.get_added(),
            })
        }
        // `@1` is reserved/unused on the wire (former `queueItem`); broker never emits it.
        Ok(cap::notify::Which::Reserved1(())) => Err(BusError::Protocol(
            "unexpected reserved notify variant".into(),
        )),
        Err(e) => Err(BusError::Protocol(format!("unknown notify variant: {e}"))),
    }
}

fn decode_hash_gens(
    h: cap::hash::Reader<'_>,
    gens: &mut std::collections::BTreeMap<String, u64>,
) -> Hash {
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
    let mut out = Vec::new();
    for f in l.iter() {
        let name = f
            .get_name()
            .map(|t| t.to_str().unwrap_or_default().to_string())
            .unwrap_or_default();
        let v = f.get_value().map(decode_val).unwrap_or(Val::Absent);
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

fn ops_overlap(a: &Op, b: &Op) -> bool {
    match (a, b) {
        (Op::Push(ka, fa), Op::Push(kb, fb)) => {
            ka == kb
                && fa
                    .iter()
                    .any(|(name, _)| fb.iter().any(|(other, _)| name == other))
        }
        (Op::Expire(ka, _), Op::Push(kb, _) | Op::Expire(kb, _))
        | (Op::Push(ka, _), Op::Expire(kb, _)) => ka == kb,
        (
            Op::SetAdd(sa, ma) | Op::SetRemove(sa, ma),
            Op::SetAdd(sb, mb) | Op::SetRemove(sb, mb),
        ) => sa == sb && ma == mb,
        (
            Op::FaultRaise {
                group: ga,
                code: ca,
            }
            | Op::FaultClear {
                group: ga,
                code: ca,
            },
            Op::FaultRaise {
                group: gb,
                code: cb,
            }
            | Op::FaultClear {
                group: gb,
                code: cb,
            },
        ) => ga == gb && ca == cb,
        _ => false,
    }
}

fn completion_expiry(
    purpose: &ExchangePurpose,
    fingerprint: &[u8],
    deadline: Instant,
) -> Option<Instant> {
    if let ExchangePurpose::Owned(ops, _) = purpose {
        // A mixed transaction may publish a topic: never treat a later
        // identical side-effect request as the previous call.
        if ops.iter().any(|op| matches!(op, Op::TopicPublish(..))) {
            return None;
        }
        return Some(deadline);
    }
    if !matches!(purpose, ExchangePurpose::Ordinary) {
        return None;
    }
    let message = wire::read(fingerprint).ok()??;
    let envelope = message.get_root::<cap::envelope::Reader>().ok()?;
    let cap::envelope::Which::Request(request) = envelope.which().ok()? else {
        return None;
    };
    match request.ok()?.which().ok()? {
        cap::request::Which::StateGet(_) => Some(deadline),
        cap::request::Which::Status(_)
        | cap::request::Which::SetHas(_)
        | cap::request::Which::SetAll(_) => Some(deadline),
        cap::request::Which::StateSubscribe(_)
        | cap::request::Which::TopicSubscribe(_)
        | cap::request::Which::SetSubscribe(_)
        | cap::request::Which::RpcRegister(_) => Some(deadline),
        _ => None,
    }
}

#[cfg(test)]
#[path = "../tests/unit/client_scheduling_tests.rs"]
mod scheduling_tests;
