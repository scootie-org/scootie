//! The `scootie-broker` state machine and its socket server.
//!
//! The broker is the single owner of all state and of the clock: every atomic
//! operation (`Fault.raise/clear`, `State.seedIfAbsent`,
//! `Transaction`) is one call applied under one lock,
//! and change-detection happens here so an unchanged value emits nothing.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{Shutdown, TcpListener};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use capnp::message::Reader;
use capnp::serialize::OwnedSegments;
use parking_lot::{Condvar, Mutex, MutexGuard};

use crate::bus_capnp as cap;
use crate::settings::{self, Schema};
use crate::state_keys_capnp::StateKey;
use crate::wire;

pub type ConnId = u64;

/// Per-subscriber outbound byte cap: 8 MiB provides headroom for a healthy
/// burst while preventing a stuck client from exhausting broker memory. A
/// client that overruns either bound is disconnected.
const OUTBOUND_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Message-count bound as well: many tiny messages must not grow the broker
/// without ever tripping the byte budget.
const OUTBOUND_MAX_MESSAGES: usize = 1024;
/// Maximum queued items per named queue.
const QUEUE_MAX_ITEMS: usize = 1024;
/// Maximum byte length of a single queue or topic payload.
const MAX_PAYLOAD_BYTES: usize = 1024 * 1024;
/// Default retained history cap when `TopicPublish.maxLen == 0`.
const TOPIC_DEFAULT_MAX_LEN: u32 = 256;
/// Hard ceiling for `TopicPublish.maxLen` so a client cannot request unbounded retention.
const TOPIC_MAX_LEN: u32 = 4096;
/// How long one `write_all` to a client may block before it is treated as slow.
const WRITE_TIMEOUT: Duration = Duration::from_millis(500);
/// How often an idle writer re-checks the slow-client flag.
const WRITER_POLL: Duration = Duration::from_millis(100);

/// One connected client's outbound side: a bounded channel, the bytes queued in
/// it, and the slow-consumer disconnect flag.
struct Conn {
    tx: SyncSender<Vec<u8>>,
    pending: Arc<AtomicUsize>,
    overflowed: Arc<AtomicBool>,
}

/// The receive end of a connection's outbound channel. Dequeuing frees the byte
/// budget, so the accounting lives on the receive side.
pub struct Outbound {
    rx: Receiver<Vec<u8>>,
    pending: Arc<AtomicUsize>,
    overflowed: Arc<AtomicBool>,
}

impl Outbound {
    pub fn recv(&self) -> Result<Vec<u8>, mpsc::RecvError> {
        let bytes = self.rx.recv()?;
        self.pending.fetch_sub(bytes.len(), Ordering::Relaxed);
        Ok(bytes)
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<Vec<u8>, RecvTimeoutError> {
        let bytes = self.rx.recv_timeout(timeout)?;
        self.pending.fetch_sub(bytes.len(), Ordering::Relaxed);
        Ok(bytes)
    }

    /// True once the broker has given up on this client's slow reading.
    pub fn overflowed(&self) -> bool {
        self.overflowed.load(Ordering::Relaxed)
    }
}

/// A typed state value. `Absent` only ever appears in a delta — it means the
/// field was deleted.
#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    Absent,
    Text(String),
    Int(i64),
    Bool(bool),
    Float(f64),
}

/// Text form of a typed value: text as-is, numbers and bools via their own
/// `Display`, and a deleted field as the empty string. Callers that need a
/// distinct rendering of `Absent` still map it themselves.
impl std::fmt::Display for Val {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Val::Absent => Ok(()),
            Val::Text(s) => f.write_str(s),
            Val::Int(i) => write!(f, "{i}"),
            Val::Bool(b) => write!(f, "{b}"),
            Val::Float(x) => write!(f, "{x}"),
        }
    }
}

pub type Hash = BTreeMap<String, Val>;

/// `k` as an integer: a typed int, a decimal text value, or a bool (`1`/`0`).
pub fn field_u64(h: &Hash, k: &str) -> Option<u64> {
    match h.get(k) {
        Some(Val::Int(i)) => Some(*i as u64),
        Some(Val::Text(t)) => t.parse::<u64>().ok(),
        Some(Val::Bool(b)) => Some(*b as u64),
        _ => None,
    }
}

/// `k` as a bool: a typed bool or the text values `true`/`false`.
pub fn field_bool(h: &Hash, k: &str) -> Option<bool> {
    match h.get(k) {
        Some(Val::Bool(b)) => Some(*b),
        Some(Val::Text(t)) => match t.as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// `k` as text: text as-is, an int or bool via its `Display`.
pub fn field_text(h: &Hash, k: &str) -> Option<String> {
    match h.get(k) {
        Some(Val::Text(t)) => Some(t.clone()),
        Some(Val::Int(i)) => Some(i.to_string()),
        Some(Val::Bool(b)) => Some(b.to_string()),
        _ => None,
    }
}

struct Topic {
    entries: VecDeque<(u64, Vec<u8>)>,
    next_seq: u64,
    max_len: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Sub {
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

/// The fault the broker raises when the settings store cannot be persisted.
/// Adds `system:fault` set membership plus one `events:faults` entry; consumers
/// read the set/topic rather than the broker log.
const DATA_STORE_GROUP: &str = "system";
const DATA_STORE_CODE: &str = "data-store-unwritable";

struct PendingCall {
    handler: ConnId,
    reply: Option<(Vec<u8>, String)>,
}

/// Captured pre-overlay values of the service-mode keys. `None` means the key
/// was absent before applying the overlay: clearing drops it or falls back to
/// the schema default.
#[derive(Clone, Default)]
struct OverlayBase {
    values: BTreeMap<String, Option<String>>,
}

struct Inner {
    state: HashMap<StateKey, Hash>,
    /// Per-field write counter. It advances on every accepted state write,
    /// including a write that repeats the current value, so an identical
    /// consecutive write is still observable (`bus.capnp` `Field.generation`).
    gens: HashMap<StateKey, BTreeMap<String, u64>>,
    next_generation: u64,
    expiry: HashMap<StateKey, Instant>,
    queues: HashMap<String, VecDeque<Vec<u8>>>,
    topics: HashMap<String, Topic>,
    sets: HashMap<String, BTreeSet<String>>,
    subs: Vec<Sub>,
    conns: HashMap<ConnId, Conn>,
    handlers: HashMap<String, ConnId>,
    pending: HashMap<u64, PendingCall>,
    schema: Schema,
    settings_ready: bool,
    seeded_fields: u32,
    /// The active service-mode overlay and its pre-apply snapshot.
    overlay: Option<OverlayBase>,
    /// A settings persist (`/data/settings.toml` temp+rename) has failed and
    /// the `system`/`data-store-unwritable` fault has been raised. The flag
    /// makes the fault and its log line transitions, not per-write events.
    data_store_fault: bool,
}

pub struct Broker {
    inner: Mutex<Inner>,
    // Serialize settings writers without holding up live vehicle state while
    // the persistence device completes a write/fsync. Always lock before inner.
    settings_writer: Mutex<()>,
    cv: Condvar,
    next_conn: AtomicU64,
    next_call: AtomicU64,
    settings_file: PathBuf,
}

impl Broker {
    pub fn new(schema: Schema, settings_file: PathBuf) -> Broker {
        Broker {
            settings_writer: Mutex::new(()),
            inner: Mutex::new(Inner {
                state: HashMap::new(),
                gens: HashMap::new(),
                next_generation: 0,
                expiry: HashMap::new(),
                queues: HashMap::new(),
                topics: HashMap::new(),
                sets: HashMap::new(),
                subs: Vec::new(),
                conns: HashMap::new(),
                handlers: HashMap::new(),
                pending: HashMap::new(),
                schema,
                settings_ready: false,
                seeded_fields: 0,
                overlay: None,
                data_store_fault: false,
            }),
            cv: Condvar::new(),
            next_conn: AtomicU64::new(1),
            next_call: AtomicU64::new(1),
            settings_file,
        }
    }

    pub fn settings_ready(&self) -> bool {
        self.inner.lock().settings_ready
    }

    // ---------------------------------------------------------------- seeding

    /// Seed the global settings set from the settings file and schema defaults,
    /// then flip the state-ready flag. An absent file, empty file, or empty
    /// section seeds defaults only (factory reset). Any value that fails schema
    /// validation falls back to its default.
    pub fn seed_settings(&self) -> Result<u32, String> {
        let _writer = self.settings_writer.lock();
        let mut inner = self.inner.lock();
        // A store that cannot be read at boot must not brick the board:
        // the scooter still needs a bus and (possibly factory) settings. The
        // unreadable store is a real problem, so it raises the fault here; an
        // absent file/directory is simply "no overrides" (already `Ok`).
        let over = match settings::load_overrides(&self.settings_file, &inner.schema) {
            Ok(over) => over,
            Err(_e) => {
                inner.data_store_fault = true;
                inner.fault(DATA_STORE_GROUP, DATA_STORE_CODE, true);
                log::warn!(
                    "scootie-broker: settings store unreadable \
                     ({DATA_STORE_GROUP}/{DATA_STORE_CODE}); seeding schema defaults in memory"
                );
                BTreeMap::new()
            }
        };
        // Recovery of preferences never authorizes ownership enrollment. The
        // marker survives a missing/truncated settings file; quarantine stays
        // unhealthy until explicitly repaired, even if later writes save defaults.
        let provisioned = self.settings_file.with_extension("toml.provisioned");
        let stored_credentials = over
            .iter()
            .any(|(k, v)| is_credential_setting(k) && !v.trim().is_empty());
        let recovery = inner.data_store_fault
            || self.settings_file.with_extension("toml.bad").exists()
            // A degraded boot may already have saved defaults to a nonempty
            // file. Previously provisioned ownership is still missing then.
            || (provisioned.exists() && !stored_credentials)
            || !self.settings_file.parent().is_some_and(|p|p.is_dir())
            || (self.settings_file.starts_with("/data") && !data_mounted_writable());
        inner.state.entry(StateKey::System).or_default().insert(
            "settings-store-health".into(),
            Val::Text(
                if recovery {
                    "recovery-required"
                } else {
                    "healthy"
                }
                .into(),
            ),
        );
        let mut seed = inner.schema.defaults();
        for (k, v) in over {
            if inner.schema.validate(&k, &v).is_ok() {
                seed.insert(k, v);
            }
        }
        let mut hash = Hash::new();
        for (k, v) in seed {
            hash.insert(k, Val::Text(v));
        }
        // Heal missing/invalid saved-location UUIDs before publishing settings
        // and rewrite the TOML file if any record was repaired.
        let repaired = crate::nav::heal_settings(&mut hash);
        let mut delta = Vec::with_capacity(hash.len());
        for (k, v) in &hash {
            let generation = inner.bump_generation(StateKey::Settings, k);
            delta.push(StateWrite {
                name: k.clone(),
                val: v.clone(),
                generation,
                value_changed: true,
            });
        }
        inner.state.insert(StateKey::Settings, hash);
        inner.settings_ready = true;
        inner.seeded_fields = delta.len() as u32;
        inner.emit_state_delta(StateKey::Settings, &delta);
        // Active navigation belongs to this boot, not persistent settings.
        let settings = inner
            .state
            .get(&StateKey::Settings)
            .cloned()
            .unwrap_or_default();
        let projected = apply_push(
            &mut inner,
            StateKey::Navigation,
            crate::nav::projection(None),
            false,
        );
        inner.emit_state_delta(StateKey::Navigation, &projected);
        // Persist repaired records (or newly provisioned credentials) so
        // assigned identities survive reboot. A store failure raises the
        // data-store fault while the broker still boots and serves from memory.
        let has_credentials = settings
            .iter()
            .any(|(k, v)| is_credential_setting(k) && !v.to_string().trim().is_empty());
        if repaired || (has_credentials && !provisioned.exists()) {
            let _ = self.persist_settings_with_fault(&mut inner);
        }
        // If the service-mode sidecar is active across a reboot, re-capture
        // the persisted user base values and force the overlay in memory.
        if load_overlay_active(&self.overlay_state_path()) {
            if let Err(e) = self.apply_overlay_locked(&mut inner) {
                log::warn!("scootie-broker: service overlay re-apply failed: {e}");
            }
        }
        Ok(inner.seeded_fields)
    }

    // ------------------------------------------------------------ connections

    /// Register a connection; the returned receiver yields every byte blob the
    /// broker wants written to that connection (responses and notifications).
    /// The channel is bounded.
    pub fn connect(&self) -> (ConnId, Outbound) {
        let conn = self.next_conn.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(OUTBOUND_MAX_MESSAGES);
        let pending = Arc::new(AtomicUsize::new(0));
        let overflowed = Arc::new(AtomicBool::new(false));
        self.inner.lock().conns.insert(
            conn,
            Conn {
                tx,
                pending: pending.clone(),
                overflowed: overflowed.clone(),
            },
        );
        (
            conn,
            Outbound {
                rx,
                pending,
                overflowed,
            },
        )
    }

    pub fn disconnect(&self, conn: ConnId) {
        let mut inner = self.inner.lock();
        inner.conns.remove(&conn);
        inner.subs.retain(|s| sub_conn(s) != conn);
        inner.handlers.retain(|_, c| *c != conn);
        // Any call waiting on this handler can never be answered.
        for p in inner.pending.values_mut() {
            if p.handler == conn && p.reply.is_none() {
                p.reply = Some((Vec::new(), "rpc handler disconnected".to_string()));
            }
        }
        self.cv.notify_all();
    }

    /// Handle one inbound message on `conn`. Blocking operations (queue receive,
    /// RPC) wait on the broker condvar without holding the lock.
    pub fn dispatch(&self, conn: ConnId, msg: &Reader<OwnedSegments>) {
        let root = match msg.get_root::<cap::envelope::Reader>() {
            Ok(r) => r,
            Err(_) => return,
        };
        let req = match root.which() {
            Ok(cap::envelope::Which::Request(r)) => match r {
                Ok(r) => r,
                Err(_) => return,
            },
            _ => return, // the broker only accepts requests from clients
        };
        self.on_request(conn, req);
    }

    fn on_request(&self, conn: ConnId, req: cap::request::Reader<'_>) {
        let id = req.get_id();
        match req.which() {
            Err(_) => self.reply_err(conn, id, "unknown request variant"),
            Ok(cap::request::Which::StateGet(k)) => {
                let key = match k {
                    Ok(k) => match k.get_key() {
                        Ok(k) => k,
                        Err(_) => return self.reply_err(conn, id, "bad key"),
                    },
                    Err(_) => return self.reply_err(conn, id, "bad key"),
                };
                let mut inner = self.inner.lock();
                inner.expire_now(key);
                if key == StateKey::Settings && !inner.settings_ready {
                    return self.reply_err_locked(&inner, conn, id, "settings not ready");
                }
                let hash = inner.state.get(&key).cloned().unwrap_or_default();
                let gens = inner.gens.get(&key).cloned().unwrap_or_default();
                let bytes = wire::encode(|e| {
                    let mut r = e.init_response();
                    r.set_id(id);
                    r.set_ok(true);
                    fill_hash(r.reborrow().init_hash(), &hash, &gens);
                });
                inner.send(conn, bytes);
            }
            Ok(cap::request::Which::StatePush(Ok(p))) => {
                self.on_push(conn, id, p, false);
            }
            Ok(cap::request::Which::StatePush(Err(_))) => {
                self.reply_err(conn, id, "bad state push");
            }
            Ok(cap::request::Which::StateSeedIfAbsent(Ok(p))) => {
                self.on_push(conn, id, p, true);
            }
            Ok(cap::request::Which::StateSeedIfAbsent(Err(_))) => {
                self.reply_err(conn, id, "bad state seed");
            }
            Ok(cap::request::Which::StateSubscribe(k)) => {
                let k = match k {
                    Ok(k) => k,
                    Err(_) => return self.reply_err(conn, id, "bad key"),
                };
                let key = match k.get_key() {
                    Ok(k) => k,
                    Err(_) => return self.reply_err(conn, id, "bad key"),
                };
                let field = text(k.get_field());
                let mut inner = self.inner.lock();
                // An expired hash is recreated by the next write, so a
                // subscribe must observe the expiry, not the stale fields.
                inner.expire_now(key);
                inner.add_sub(Sub::State { conn, key, field });
                self.reply_ok_locked(&inner, conn, id);
            }
            Ok(cap::request::Which::StateExpire(x)) => {
                let x = match x {
                    Ok(x) => x,
                    Err(_) => return self.reply_err(conn, id, "bad expire"),
                };
                let key = match x.get_key() {
                    Ok(k) => k,
                    Err(_) => return self.reply_err(conn, id, "bad key"),
                };
                if key == StateKey::Settings {
                    return self.reply_err(conn, id, "persistent settings cannot expire");
                }
                let mut inner = self.inner.lock();
                inner.expiry.insert(
                    key,
                    Instant::now() + Duration::from_millis(x.get_ttl_millis()),
                );
                self.reply_ok_locked(&inner, conn, id);
            }
            Ok(cap::request::Which::QueueSend(Ok(q))) => {
                let payload = bytes_of(q.get_payload().unwrap_or_default());
                if payload.len() > MAX_PAYLOAD_BYTES {
                    return self.reply_err(conn, id, "queue payload too large");
                }
                let mut inner = self.inner.lock();
                let queue = inner.queues.entry(text(q.get_queue())).or_default();
                if queue.len() >= QUEUE_MAX_ITEMS {
                    return self.reply_err_locked(&inner, conn, id, "queue full");
                }
                queue.push_back(payload);
                self.cv.notify_all();
                self.reply_ok_locked(&inner, conn, id);
            }
            Ok(cap::request::Which::QueueSend(Err(_))) => {
                self.reply_err(conn, id, "bad queue send");
            }
            Ok(cap::request::Which::QueueReceive(Ok(q))) => {
                self.on_queue_receive(conn, id, text(q.get_queue()), q.get_deadline_millis());
            }
            Ok(cap::request::Which::QueueReceive(Err(_))) => {
                self.reply_err(conn, id, "bad queue receive");
            }
            Ok(cap::request::Which::TopicPublish(Ok(t))) => {
                self.on_topic_publish(conn, id, t);
            }
            Ok(cap::request::Which::TopicPublish(Err(_))) => {
                self.reply_err(conn, id, "bad topic publish");
            }
            Ok(cap::request::Which::TopicSubscribe(Ok(t))) => {
                self.on_topic_subscribe(conn, id, t);
            }
            Ok(cap::request::Which::TopicSubscribe(Err(_))) => {
                self.reply_err(conn, id, "bad topic subscribe");
            }
            Ok(cap::request::Which::SetAdd(Ok(s))) => {
                self.on_set(conn, id, s, true);
            }
            Ok(cap::request::Which::SetAdd(Err(_))) => {
                self.reply_err(conn, id, "bad set add");
            }
            Ok(cap::request::Which::SetRemove(Ok(s))) => {
                self.on_set(conn, id, s, false);
            }
            Ok(cap::request::Which::SetRemove(Err(_))) => {
                self.reply_err(conn, id, "bad set remove");
            }
            Ok(cap::request::Which::SetHas(Ok(s))) => {
                let inner = self.inner.lock();
                let has = inner
                    .sets
                    .get(&text(s.get_set()))
                    .map(|x| x.contains(&text(s.get_member())))
                    .unwrap_or(false);
                let bytes = wire::encode(|e| {
                    let mut r = e.init_response();
                    r.set_id(id);
                    r.set_ok(true);
                    r.set_has(has);
                });
                inner.send(conn, bytes);
            }
            Ok(cap::request::Which::SetHas(Err(_))) => {
                self.reply_err(conn, id, "bad set has");
            }
            Ok(cap::request::Which::SetAll(Ok(s))) => {
                let inner = self.inner.lock();
                let members: Vec<String> = inner
                    .sets
                    .get(&text(s.get_set()))
                    .map(|x| x.iter().cloned().collect())
                    .unwrap_or_default();
                let bytes = wire::encode(|e| {
                    let mut r = e.init_response();
                    r.set_id(id);
                    r.set_ok(true);
                    let mut l = r.reborrow().init_members(members.len() as u32);
                    for (i, m) in members.iter().enumerate() {
                        l.set(i as u32, m.as_str());
                    }
                });
                inner.send(conn, bytes);
            }
            Ok(cap::request::Which::SetAll(Err(_))) => {
                self.reply_err(conn, id, "bad set all");
            }
            Ok(cap::request::Which::SetSubscribe(Ok(s))) => {
                let name = text(s.get_set());
                let mut inner = self.inner.lock();
                inner.add_sub(Sub::Set { conn, set: name });
                self.reply_ok_locked(&inner, conn, id);
            }
            Ok(cap::request::Which::SetSubscribe(Err(_))) => {
                self.reply_err(conn, id, "bad set subscribe");
            }
            Ok(cap::request::Which::FaultRaise(Ok(f))) => {
                self.on_fault(conn, id, f, true);
            }
            Ok(cap::request::Which::FaultRaise(Err(_))) => {
                self.reply_err(conn, id, "bad fault raise");
            }
            Ok(cap::request::Which::FaultClear(Ok(f))) => {
                self.on_fault(conn, id, f, false);
            }
            Ok(cap::request::Which::FaultClear(Err(_))) => {
                self.reply_err(conn, id, "bad fault clear");
            }
            Ok(cap::request::Which::Transaction(Ok(t))) => {
                self.on_transaction(conn, id, t);
            }
            Ok(cap::request::Which::Transaction(Err(_))) => {
                self.reply_err(conn, id, "bad transaction");
            }
            Ok(cap::request::Which::RpcRegister(m)) => {
                let mut inner = self.inner.lock();
                inner.handlers.insert(text(m), conn);
                self.reply_ok_locked(&inner, conn, id);
            }
            Ok(cap::request::Which::RpcCall(Ok(c))) => {
                self.on_rpc_call(conn, id, c);
            }
            Ok(cap::request::Which::RpcCall(Err(_))) => {
                self.reply_err(conn, id, "bad rpc call");
            }
            Ok(cap::request::Which::RpcInvoke(_)) => {
                self.reply_err(conn, id, "rpcInvoke is broker->handler only")
            }
            Ok(cap::request::Which::RpcReply(Ok(rep))) => {
                let mut inner = self.inner.lock();
                if let Some(p) = inner.pending.get_mut(&rep.get_call_id()) {
                    p.reply = Some((
                        bytes_of(rep.get_payload().unwrap_or_default()),
                        text(rep.get_error()),
                    ));
                }
                self.cv.notify_all();
                self.reply_ok_locked(&inner, conn, id);
            }
            Ok(cap::request::Which::RpcReply(Err(_))) => {
                self.reply_err(conn, id, "bad rpc reply");
            }
            Ok(cap::request::Which::Status(())) => {
                let inner = self.inner.lock();
                let (ready, seeded) = (inner.settings_ready, inner.seeded_fields);
                let bytes = wire::encode(|e| {
                    let mut r = e.init_response();
                    r.set_id(id);
                    r.set_ok(true);
                    let mut st = r.reborrow().init_status();
                    st.set_settings_ready(ready);
                    st.set_seeded_fields(seeded);
                });
                inner.send(conn, bytes);
            }
        }
    }

    // ------------------------------------------------------------------- state

    fn on_push(&self, conn: ConnId, id: u64, p: cap::push::Reader<'_>, seed: bool) {
        let key = match p.get_key() {
            Ok(k) => k,
            Err(_) => return self.reply_err(conn, id, "bad key"),
        };
        let fields = match read_fields(p.get_fields()) {
            Ok(f) => f,
            Err(e) => return self.reply_err(conn, id, &e),
        };
        let _writer = (key == StateKey::Settings).then(|| self.settings_writer.lock());
        let mut inner = self.inner.lock();
        // Validate settings writes at the boundary: reject unknown/malformed fields.
        if key == StateKey::Settings {
            if !inner.settings_ready {
                return self.reply_err_locked(&inner, conn, id, "settings not ready");
            }
            for (k, v) in &fields {
                if let Err(e) = inner.schema.validate(k, &v.to_string()) {
                    return self.reply_err_locked(&inner, conn, id, &e);
                }
            }
        }
        // While the service overlay is active, an external write to one of its
        // overlaid keys updates the captured base (what a later clear restores)
        // while keeping the effective value forced.
        let mut fields = fields;
        let old_overlay = inner.overlay.clone();
        if key == StateKey::Settings {
            if let Some(overlay) = inner.overlay.as_mut() {
                for (name, val) in fields.iter_mut() {
                    if let Some(slot) = overlay.values.get_mut(name) {
                        *slot = Some(val.to_string());
                        if let Some(forced) = settings::overlay_value(name) {
                            *val = Val::Text(forced.to_string());
                        }
                    }
                }
            }
        }

        // Credentials/checkpoints must be durable before becoming visible or
        // acknowledged. Ordinary preferences retain their degraded-mode policy.
        let durable = key == StateKey::Settings
            && fields
                .iter()
                .any(|(name, _)| requires_durable_setting(name));
        if durable {
            let mut candidate = inner.state.get(&key).cloned().unwrap_or_default();
            stage_settings(&mut candidate, &fields, seed);
            if let Err(e) = self.persist_candidate_settings(&mut inner, candidate) {
                inner.overlay = old_overlay;
                return self.reply_err_locked(&inner, conn, id, &e);
            }
        }

        // `State.push` and `State.seedIfAbsent` share one implementation; the
        // only difference is the absent-or-empty guard (the `seed` flag).
        // Every accepted write advances the field generation, so two identical
        // back-to-back writes remain distinguishable by reading the hash; but
        // only a value change notifies a subscriber and appears in the reply's
        // `changed` list.
        inner.expire_now(key);
        let delta = apply_push(&mut inner, key, fields, seed);
        let bytes = wire::encode(|e| {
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
        });
        inner.emit_state_delta(key, &delta);
        if key == StateKey::Settings && !durable && delta.iter().any(|w| w.value_changed) {
            // Accepted first: the in-memory state is authoritative even when the
            // store write fails. The helper surfaces the failure as the
            // `system`/`data-store-unwritable` fault, once per transition.
            let _ = self.persist_settings_with_fault(&mut inner);
        }
        inner.send(conn, bytes);
    }

    // ------------------------------------------------------------------- queue

    fn on_queue_receive(&self, conn: ConnId, id: u64, queue: String, deadline_ms: u64) {
        let deadline = if deadline_ms == 0 {
            None
        } else {
            Some(Instant::now() + Duration::from_millis(deadline_ms))
        };
        let mut inner = self.inner.lock();
        loop {
            if !inner.conns.contains_key(&conn) {
                return;
            }
            if let Some(item) = inner.queues.get_mut(&queue).and_then(|q| q.pop_front()) {
                if inner.queues.get(&queue).is_some_and(VecDeque::is_empty) {
                    inner.queues.remove(&queue);
                }
                let bytes = wire::encode(|e| {
                    let mut r = e.init_response();
                    r.set_id(id);
                    r.set_ok(true);
                    r.reborrow().set_payload(item.as_slice());
                });
                return inner.send(conn, bytes);
            }
            let wait = match self.wait_slice(deadline) {
                Some(w) => w,
                None => {
                    let bytes = wire::encode(|e| {
                        let mut r = e.init_response();
                        r.set_id(id);
                        r.set_ok(false);
                        r.set_error("queue receive deadline exceeded");
                    });
                    return inner.send(conn, bytes);
                }
            };
            let _ = self.cv.wait_for(&mut inner, wait);
        }
    }

    // ------------------------------------------------------------------- topic

    fn on_topic_publish(&self, conn: ConnId, id: u64, t: cap::topic_publish::Reader<'_>) {
        let topic = text(t.get_topic());
        let payload = bytes_of(t.get_payload().unwrap_or_default());
        if payload.len() > MAX_PAYLOAD_BYTES {
            return self.reply_err(conn, id, "topic payload too large");
        }
        let max_len = Some(t.get_max_len()).filter(|m| *m > 0);
        let mut inner = self.inner.lock();
        let (seq, notify) = inner.append_topic(&topic, &payload, max_len);
        let bytes = wire::encode(|e| {
            let mut r = e.init_response();
            r.set_id(id);
            r.set_ok(true);
            r.set_seq(seq);
        });
        inner.emit_topic(&notify, seq, &payload);
        inner.send(conn, bytes);
    }

    fn on_topic_subscribe(&self, conn: ConnId, id: u64, t: cap::topic_subscribe::Reader<'_>) {
        let topic = text(t.get_topic());
        let mut inner = self.inner.lock();
        let replay: Vec<(u64, Vec<u8>)> = inner
            .topics
            .get(&topic)
            .map(|tp| {
                tp.entries
                    .iter()
                    .filter(|(s, _)| *s >= t.get_from_seq())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        inner.add_sub(Sub::Topic {
            conn,
            topic: topic.clone(),
        });
        let ack = wire::encode(|e| {
            let mut r = e.init_response();
            r.set_id(id);
            r.set_ok(true);
        });
        inner.send(conn, ack);
        for (seq, payload) in replay {
            inner.send(conn, topic_entry_msg(&topic, seq, &payload));
        }
    }

    // --------------------------------------------------------------------- set

    fn on_set(&self, conn: ConnId, id: u64, s: cap::set_op::Reader<'_>, add: bool) {
        let name = text(s.get_set());
        let member = text(s.get_member());
        let mut inner = self.inner.lock();
        let changed = {
            let set = inner.sets.entry(name.clone()).or_default();
            if add {
                set.insert(member.clone())
            } else {
                set.remove(&member)
            }
        };
        let bytes = wire::encode(|e| {
            let mut r = e.init_response();
            r.set_id(id);
            r.set_ok(true);
            if changed {
                let mut l = r.reborrow().init_changed(1);
                l.set(0, member.as_str());
            } else {
                r.reborrow().init_changed(0);
            }
        });
        if changed {
            inner.emit_set(&name, &member, add);
        }
        inner.send(conn, bytes);
    }

    // ------------------------------------------------------------------- fault

    /// Persist the settings state, surfacing a `/data` store failure as ONE
    /// bus fault (`system`/`data-store-unwritable`) with one log line per
    /// transition, and clearing it on the next successful persist.
    ///
    /// The broker never exits on this failure: the in-memory settings stay
    /// authoritative (the scooter runs, possibly on factory defaults) and every
    /// later accepted write retries the persist. `inner.data_store_fault` makes
    /// repeated failures silent, so a full disk does not flood the log or the
    /// fault stream.
    fn persist_settings_with_fault(&self, inner: &mut MutexGuard<'_, Inner>) -> Result<(), String> {
        let hash = inner
            .state
            .get(&StateKey::Settings)
            .cloned()
            .unwrap_or_default();
        self.persist_candidate_settings(inner, hash)
    }

    fn persist_candidate_settings(
        &self,
        inner: &mut MutexGuard<'_, Inner>,
        mut candidate: Hash,
    ) -> Result<(), String> {
        // Service mode is a temporary overlay; a periodic trip checkpoint must
        // not turn its forced values into permanent user preferences.
        if let Some(overlay) = &inner.overlay {
            for (name, base) in &overlay.values {
                match base {
                    Some(value) => {
                        candidate.insert(name.clone(), Val::Text(value.clone()));
                    }
                    None => {
                        candidate.remove(name);
                    }
                }
            }
        }
        let schema = inner.schema.clone();
        // The settings writer gate keeps this snapshot ordered with other
        // settings writes. Live state reads/writes continue during disk I/O.
        let result = MutexGuard::unlocked(inner, || {
            persist_settings(candidate, &schema, &self.settings_file)
        });
        match &result {
            Err(e) => {
                if !inner.data_store_fault {
                    inner.data_store_fault = true;
                    inner.fault(DATA_STORE_GROUP, DATA_STORE_CODE, true);
                    log::warn!(
                        "scootie-broker: data store unwritable ({DATA_STORE_GROUP}/{DATA_STORE_CODE}): \
                         {e}"
                    );
                }
            }
            Ok(()) => {
                if inner.data_store_fault {
                    inner.data_store_fault = false;
                    inner.fault(DATA_STORE_GROUP, DATA_STORE_CODE, false);
                    log::info!(
                        "scootie-broker: data store writable again \
                         ({DATA_STORE_GROUP}/{DATA_STORE_CODE} cleared)"
                    );
                }
            }
        }
        result
    }

    /// `Fault.raise` / `Fault.clear` — atomic, idempotent, change-detecting
    /// fault update: mutate the set, append to the fault topic and notify,
    /// **only when the set changed**.
    fn on_fault(&self, conn: ConnId, id: u64, f: cap::fault::Reader<'_>, raise: bool) {
        let code = text(f.get_code());
        let group = text(f.get_group());
        let mut inner = self.inner.lock();
        let changed = inner.fault(&group, &code, raise);
        let bytes = wire::encode(|e| {
            let mut r = e.init_response();
            r.set_id(id);
            r.set_ok(true);
            if changed {
                let mut l = r.reborrow().init_changed(1);
                l.set(0, code.as_str());
            } else {
                r.reborrow().init_changed(0);
            }
        });
        inner.send(conn, bytes);
    }

    // ------------------------------------------------------------- transaction

    /// `MULTI`/`EXEC`: every op in the batch is applied under one lock, so no
    /// subscriber can observe a half-applied transaction.
    fn on_transaction(&self, conn: ConnId, id: u64, t: cap::transaction::Reader<'_>) {
        let ops = match t.get_ops() {
            Ok(o) => o,
            Err(_) => return self.reply_err(conn, id, "bad transaction"),
        };
        let writes_settings = ops.iter().any(|op| match op.which() {
            Ok(cap::op::Which::Push(p)) | Ok(cap::op::Which::SeedIfAbsent(p)) => p
                .ok()
                .is_some_and(|p| p.get_key().ok() == Some(StateKey::Settings)),
            _ => false,
        });
        let _writer = writes_settings.then(|| self.settings_writer.lock());
        let mut inner = self.inner.lock();
        // Validate every op before mutating any state: an invalid key, bad
        // payload, or rejected settings write aborts the whole batch cleanly.
        let mut candidate = inner
            .state
            .get(&StateKey::Settings)
            .cloned()
            .unwrap_or_default();
        let mut durable = false;
        for op in ops.iter() {
            match op.which() {
                Err(_) => return self.reply_err_locked(&inner, conn, id, "unknown transaction op"),
                Ok(cap::op::Which::Expire(x)) => {
                    let x = match x {
                        Ok(x) => x,
                        Err(_) => return self.reply_err_locked(&inner, conn, id, "bad expire"),
                    };
                    let key = match x.get_key() {
                        Ok(k) => k,
                        Err(_) => return self.reply_err_locked(&inner, conn, id, "bad key"),
                    };
                    if key == StateKey::Settings {
                        return self.reply_err_locked(
                            &inner,
                            conn,
                            id,
                            "persistent settings cannot expire",
                        );
                    }
                }
                Ok(cap::op::Which::Push(p)) | Ok(cap::op::Which::SeedIfAbsent(p)) => {
                    let p = match p {
                        Ok(p) => p,
                        Err(_) => return self.reply_err_locked(&inner, conn, id, "bad state op"),
                    };
                    let key = match p.get_key() {
                        Ok(k) => k,
                        Err(_) => return self.reply_err_locked(&inner, conn, id, "bad key"),
                    };
                    let fields = match read_fields(p.get_fields()) {
                        Ok(f) => f,
                        Err(e) => return self.reply_err_locked(&inner, conn, id, &e),
                    };
                    if key == StateKey::Settings {
                        if !inner.settings_ready {
                            return self.reply_err_locked(&inner, conn, id, "settings not ready");
                        }
                        for (k, v) in &fields {
                            if let Err(e) = inner.schema.validate(k, &v.to_string()) {
                                return self.reply_err_locked(&inner, conn, id, &e);
                            }
                        }
                        durable |= fields
                            .iter()
                            .any(|(name, _)| requires_durable_setting(name));
                        let seed = matches!(op.which(), Ok(cap::op::Which::SeedIfAbsent(_)));
                        stage_settings(&mut candidate, &fields, seed);
                    }
                }
                Ok(cap::op::Which::TopicPublish(tp)) => {
                    let tp = match tp {
                        Ok(tp) => tp,
                        Err(_) => {
                            return self.reply_err_locked(&inner, conn, id, "bad topic publish")
                        }
                    };
                    if tp.get_payload().unwrap_or_default().len() > MAX_PAYLOAD_BYTES {
                        return self.reply_err_locked(&inner, conn, id, "topic payload too large");
                    }
                }
                Ok(cap::op::Which::SetAdd(Err(_)))
                | Ok(cap::op::Which::SetRemove(Err(_)))
                | Ok(cap::op::Which::FaultRaise(Err(_)))
                | Ok(cap::op::Which::FaultClear(Err(_))) => {
                    return self.reply_err_locked(&inner, conn, id, "bad transaction op");
                }
                Ok(cap::op::Which::SetAdd(Ok(_)))
                | Ok(cap::op::Which::SetRemove(Ok(_)))
                | Ok(cap::op::Which::FaultRaise(Ok(_)))
                | Ok(cap::op::Which::FaultClear(Ok(_))) => {}
            }
        }
        if durable {
            if let Err(e) = self.persist_candidate_settings(&mut inner, candidate) {
                return self.reply_err_locked(&inner, conn, id, &e);
            }
        }
        let mut touched_settings = false;
        for op in ops.iter() {
            match op.which() {
                Ok(cap::op::Which::Push(Ok(p))) => {
                    if let Ok(key) = p.get_key() {
                        touched_settings |= key == StateKey::Settings;
                        let fields = read_fields(p.get_fields()).unwrap_or_default();
                        inner.expire_now(key);
                        let delta = apply_push(&mut inner, key, fields, false);
                        inner.emit_state_delta(key, &delta);
                    }
                }
                Ok(cap::op::Which::SeedIfAbsent(Ok(p))) => {
                    if let Ok(key) = p.get_key() {
                        touched_settings |= key == StateKey::Settings;
                        let fields = read_fields(p.get_fields()).unwrap_or_default();
                        inner.expire_now(key);
                        let delta = apply_push(&mut inner, key, fields, true);
                        inner.emit_state_delta(key, &delta);
                    }
                }
                Ok(cap::op::Which::SetAdd(Ok(s))) => {
                    let name = text(s.get_set());
                    let m = text(s.get_member());
                    if inner
                        .sets
                        .entry(name.clone())
                        .or_default()
                        .insert(m.clone())
                    {
                        inner.emit_set(&name, &m, true);
                    }
                }
                Ok(cap::op::Which::SetRemove(Ok(s))) => {
                    let name = text(s.get_set());
                    let m = text(s.get_member());
                    if inner.sets.entry(name.clone()).or_default().remove(&m) {
                        inner.emit_set(&name, &m, false);
                    }
                }
                Ok(cap::op::Which::TopicPublish(Ok(tp))) => {
                    let topic = text(tp.get_topic());
                    let payload = bytes_of(tp.get_payload().unwrap_or_default());
                    let max = Some(tp.get_max_len()).filter(|m| *m > 0);
                    let (seq, notify) = inner.append_topic(&topic, &payload, max);
                    inner.emit_topic(&notify, seq, &payload);
                }
                Ok(cap::op::Which::FaultRaise(Ok(f))) => {
                    inner.fault(&text(f.get_group()), &text(f.get_code()), true);
                }
                Ok(cap::op::Which::FaultClear(Ok(f))) => {
                    inner.fault(&text(f.get_group()), &text(f.get_code()), false);
                }
                Ok(cap::op::Which::Expire(Ok(x))) => {
                    if let Ok(key) = x.get_key() {
                        inner.expiry.insert(
                            key,
                            Instant::now() + Duration::from_millis(x.get_ttl_millis()),
                        );
                    }
                }
                _ => {}
            }
        }
        self.reply_ok_locked(&inner, conn, id);
        if touched_settings && !durable {
            if let Err(e) = self.persist_settings_with_fault(&mut inner) {
                // Already raised + logged once by the transition helper.
                let _ = e;
            }
        }
    }

    // --------------------------------------------------------------------- rpc

    fn on_rpc_call(&self, conn: ConnId, id: u64, c: cap::rpc_call::Reader<'_>) {
        let method = text(c.get_method());
        let payload = bytes_of(c.get_payload().unwrap_or_default());
        let deadline = c.get_deadline_millis();
        let writes_settings = method == settings::OVERLAY_METHOD
            || (crate::nav::is_builtin(&method) && !crate::nav::is_navigation(&method));
        let _writer = writes_settings.then(|| self.settings_writer.lock());
        let mut inner = self.inner.lock();
        if method == settings::OVERLAY_METHOD {
            return self.on_overlay_rpc(conn, id, &payload, &mut inner);
        }
        if crate::nav::is_builtin(&method) {
            return self.on_builtin_rpc(conn, id, &method, &payload, &mut inner);
        }
        let handler = match inner.handlers.get(&method) {
            Some(h) => *h,
            None => {
                return self.reply_err_locked(&inner, conn, id, &format!("no handler for {method}"))
            }
        };
        let call_id = self.next_call.fetch_add(1, Ordering::Relaxed);
        inner.pending.insert(
            call_id,
            PendingCall {
                handler,
                reply: None,
            },
        );
        let invoke = wire::encode(|e| {
            let mut r = e.init_request();
            r.set_id(call_id);
            let mut i = r.reborrow().init_rpc_invoke();
            i.set_call_id(call_id);
            i.set_method(method.as_str());
            i.set_payload(payload.as_slice());
        });
        inner.send(handler, invoke);

        let deadline = if deadline == 0 {
            None
        } else {
            Some(Instant::now() + Duration::from_millis(deadline))
        };
        loop {
            if !inner.conns.contains_key(&conn) {
                inner.pending.remove(&call_id);
                return;
            }
            if let Some(p) = inner.pending.get(&call_id) {
                if let Some((payload, err)) = &p.reply {
                    let (payload, err) = (payload.clone(), err.clone());
                    inner.pending.remove(&call_id);
                    let bytes = wire::encode(|e| {
                        let mut r = e.init_response();
                        r.set_id(id);
                        if err.is_empty() {
                            r.set_ok(true);
                            r.reborrow().set_payload(payload.as_slice());
                        } else {
                            r.set_ok(false);
                            r.set_error(err.as_str());
                        }
                    });
                    return inner.send(conn, bytes);
                }
            }
            let wait = match self.wait_slice(deadline) {
                Some(w) => w,
                None => {
                    inner.pending.remove(&call_id);
                    let bytes = wire::encode(|e| {
                        let mut r = e.init_response();
                        r.set_id(id);
                        r.set_ok(false);
                        r.set_error("rpc deadline exceeded");
                    });
                    return inner.send(conn, bytes);
                }
            };
            let _ = self.cv.wait_for(&mut inner, wait);
        }
    }

    // ---------------------------------------------------------- built-in rpc

    /// Apply navigation commands or persist saved-location changes.
    fn on_builtin_rpc(
        &self,
        conn: ConnId,
        id: u64,
        method: &str,
        payload: &[u8],
        inner: &mut MutexGuard<'_, Inner>,
    ) {
        let mut settings_dirty = false;
        let result: Result<Vec<u8>, String> = if crate::nav::is_navigation(method) {
            crate::nav::navigation_call(method, payload).map(|fields| {
                let delta = apply_push(inner, StateKey::Navigation, fields, false);
                inner.emit_state_delta(StateKey::Navigation, &delta);
                b"{}".to_vec()
            })
        } else {
            let old = inner
                .state
                .get(&StateKey::Settings)
                .cloned()
                .unwrap_or_default();
            let mut next = old.clone();
            match crate::nav::destination_call(&mut next, method, payload) {
                Ok(payload) => {
                    let ops = diff_hash(&old, &next);
                    if !ops.is_empty() {
                        let delta = apply_push(inner, StateKey::Settings, ops, false);
                        inner.emit_state_delta(StateKey::Settings, &delta);
                        settings_dirty = true;
                    }
                    Ok(payload)
                }
                Err(e) => Err(e),
            }
        };
        match result {
            Ok(payload) => {
                if settings_dirty {
                    let _ = self.persist_settings_with_fault(inner);
                }
                let bytes = wire::encode(|e| {
                    let mut r = e.init_response();
                    r.set_id(id);
                    r.set_ok(true);
                    r.set_payload(payload.as_slice());
                });
                inner.send(conn, bytes);
            }
            Err(err) => self.reply_err_locked(inner, conn, id, &err),
        }
    }

    /// `settings:overlay` — broker-owned RPC for applying or clearing the
    /// service-mode overlay (`apply:service` / `clear:service`). The reply is
    /// empty on success.
    fn on_overlay_rpc(
        &self,
        conn: ConnId,
        id: u64,
        payload: &[u8],
        inner: &mut MutexGuard<'_, Inner>,
    ) {
        let cmd = String::from_utf8_lossy(payload);
        let result = match cmd.trim() {
            settings::OVERLAY_APPLY => self.apply_overlay_locked(inner),
            settings::OVERLAY_CLEAR => self.clear_overlay_locked(inner),
            _ => Err(format!("unknown service overlay command {cmd:?}")),
        };
        match result {
            Ok(()) => self.reply_ok_locked(inner, conn, id),
            Err(e) => self.reply_err_locked(inner, conn, id, &e),
        }
    }

    /// Capture the base values and force service mode atomically. The captured
    /// base is what a later clear restores; the forced values are never
    /// persisted to `/data/settings.toml`, so a reboot recovers the user's
    /// configuration.
    fn apply_overlay_locked(&self, inner: &mut MutexGuard<'_, Inner>) -> Result<(), String> {
        if inner.overlay.is_some() {
            return Ok(());
        }
        let current = inner
            .state
            .get(&StateKey::Settings)
            .cloned()
            .unwrap_or_default();
        let mut base = BTreeMap::new();
        let mut writes: Vec<(String, Val)> = Vec::with_capacity(settings::OVERLAY_FIELDS.len() + 1);
        for (key, forced) in settings::OVERLAY_FIELDS {
            base.insert(key.to_string(), current.get(key).map(|v| v.to_string()));
            writes.push((key.to_string(), Val::Text(forced.to_string())));
        }
        writes.push((
            settings::OVERLAY_STATUS.to_string(),
            Val::Text("true".to_string()),
        ));
        log::info!("service overlay enabled");
        inner.overlay = Some(OverlayBase { values: base });
        let delta = apply_push(inner, StateKey::Settings, writes, false);
        inner.emit_state_delta(StateKey::Settings, &delta);
        if let Err(e) = MutexGuard::unlocked(inner, || {
            save_overlay_active(&self.overlay_state_path(), true)
        }) {
            log::warn!("scootie-broker: persist service overlay flag: {e}");
        }
        Ok(())
    }

    /// Restore the captured base values (absent keys fall back to the schema
    /// default or are dropped), clear the status flag and persist the restored
    /// user base.
    fn clear_overlay_locked(&self, inner: &mut MutexGuard<'_, Inner>) -> Result<(), String> {
        let Some(base) = inner.overlay.take() else {
            return Ok(());
        };
        log::info!("service overlay disabled; restoring user settings");
        let defaults = inner.schema.defaults();
        let mut writes: Vec<(String, Val)> = Vec::with_capacity(base.values.len() + 1);
        for (key, old) in &base.values {
            let val = match old {
                Some(v) => Val::Text(v.clone()),
                None => match defaults.get(key) {
                    Some(d) => Val::Text(d.clone()),
                    None => Val::Absent,
                },
            };
            writes.push((key.clone(), val));
        }
        writes.push((
            settings::OVERLAY_STATUS.to_string(),
            Val::Text("false".to_string()),
        ));
        let delta = apply_push(inner, StateKey::Settings, writes, false);
        inner.emit_state_delta(StateKey::Settings, &delta);
        let _ = self.persist_settings_with_fault(inner);
        if let Err(e) = MutexGuard::unlocked(inner, || {
            save_overlay_active(&self.overlay_state_path(), false)
        }) {
            log::warn!("scootie-broker: persist service overlay flag: {e}");
        }
        Ok(())
    }

    /// Sidecar state file (`service-mode.json`), located beside the settings TOML.
    fn overlay_state_path(&self) -> PathBuf {
        self.settings_file
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("service-mode.json")
    }

    // ----------------------------------------------------------------- helpers

    /// Remaining wait, or `None` if the deadline has already passed. `None`
    /// deadline (infinite) waits in one-hour slices and re-checks.
    fn wait_slice(&self, deadline: Option<Instant>) -> Option<Duration> {
        match deadline {
            None => Some(Duration::from_secs(3600)),
            Some(d) => {
                let now = Instant::now();
                if now >= d {
                    None
                } else {
                    Some(d - now)
                }
            }
        }
    }

    fn reply_ok_locked(&self, inner: &Inner, conn: ConnId, id: u64) {
        let bytes = wire::encode(|e| {
            let mut r = e.init_response();
            r.set_id(id);
            r.set_ok(true);
        });
        inner.send(conn, bytes);
    }

    fn reply_err(&self, conn: ConnId, id: u64, msg: &str) {
        let inner = self.inner.lock();
        self.reply_err_locked(&inner, conn, id, msg);
    }

    fn reply_err_locked(&self, inner: &Inner, conn: ConnId, id: u64, msg: &str) {
        let bytes = wire::encode(|e| {
            let mut r = e.init_response();
            r.set_id(id);
            r.set_ok(false);
            r.set_error(msg);
        });
        inner.send(conn, bytes);
    }
}

/// One accepted state write. Every write advances the generation;
/// `value_changed` tracks whether the stored value actually changed for the
/// response's `changed` list, subscriber notifications, and settings persistence.
struct StateWrite {
    name: String,
    val: Val,
    generation: u64,
    value_changed: bool,
}

/// The one hash-write primitive: apply a `State.push` or `State.seedIfAbsent`
/// to one hash, returning the written fields with the generation each write received.
fn apply_push(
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

fn is_absent_or_empty(existing: Option<&Val>) -> bool {
    match existing {
        None => true,
        Some(Val::Text(s)) => s.is_empty(),
        Some(_) => false,
    }
}

/// The state ops that turn one settings hash into another; absent keys are
/// deleted. The destination provider works on a copy so a failed call cannot
/// leave a half-applied record.
fn diff_hash(old: &Hash, new: &Hash) -> Vec<(String, Val)> {
    let mut ops = Vec::new();
    for (k, v) in new {
        if old.get(k) != Some(v) {
            ops.push((k.clone(), v.clone()));
        }
    }
    for k in old.keys() {
        if !new.contains_key(k) {
            ops.push((k.clone(), Val::Absent));
        }
    }
    ops
}

impl Inner {
    /// Queue one outbound message. The queue is bounded by both bytes and
    /// messages; a client that overruns it is flagged for disconnect and
    /// receives nothing further. Its writer thread notices the flag, closes the
    /// socket, and the reader side tears the connection down.
    fn send(&self, conn: ConnId, bytes: Vec<u8>) {
        let Some(c) = self.conns.get(&conn) else {
            return;
        };
        if c.overflowed.load(Ordering::Relaxed) {
            return;
        }
        let n = bytes.len();
        let queued = c.pending.fetch_add(n, Ordering::Relaxed);
        if queued.saturating_add(n) > OUTBOUND_MAX_BYTES {
            c.pending.fetch_sub(n, Ordering::Relaxed);
            return self.disconnect_slow(conn, c);
        }
        match c.tx.try_send(bytes) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                c.pending.fetch_sub(n, Ordering::Relaxed);
                self.disconnect_slow(conn, c);
            }
            Err(TrySendError::Disconnected(_)) => {
                c.pending.fetch_sub(n, Ordering::Relaxed);
            }
        }
    }

    /// Mark a slow consumer; the log line is emitted once per connection.
    fn disconnect_slow(&self, conn: ConnId, c: &Conn) {
        if !c.overflowed.swap(true, Ordering::Relaxed) {
            log::warn!(
                "scootie-broker: connection {conn} outbound queue over {OUTBOUND_MAX_BYTES} bytes / {OUTBOUND_MAX_MESSAGES} messages; disconnecting slow client"
            );
        }
    }

    fn expire_now(&mut self, key: StateKey) {
        if let Some(at) = self.expiry.get(&key) {
            if Instant::now() >= *at {
                self.expiry.remove(&key);
                self.state.remove(&key);
            }
        }
    }

    /// Assign the next write generation to one field.
    fn bump_generation(&mut self, key: StateKey, field: &str) -> u64 {
        self.next_generation += 1;
        self.gens
            .entry(key)
            .or_default()
            .insert(field.to_string(), self.next_generation);
        self.next_generation
    }

    fn emit_state_delta(&self, key: StateKey, changed: &[StateWrite]) {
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

    fn add_sub(&mut self, sub: Sub) {
        if !self.subs.contains(&sub) {
            self.subs.push(sub);
        }
    }

    fn append_topic(&mut self, topic: &str, payload: &[u8], max_len: Option<u32>) -> (u64, String) {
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

    fn emit_topic(&self, topic: &str, seq: u64, payload: &[u8]) {
        let bytes = topic_entry_msg(topic, seq, payload);
        for sub in &self.subs {
            if let Sub::Topic { conn, topic: t } = sub {
                if t == topic {
                    self.send(*conn, bytes.clone());
                }
            }
        }
    }

    fn emit_set(&self, set: &str, member: &str, added: bool) {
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

    /// The fault-script semantics: mutate the set, and only when it actually
    /// changed, append to `events:faults` and notify subscribers. Returns
    /// whether the set changed.
    fn fault(&mut self, group: &str, code: &str, raise: bool) -> bool {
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

fn sub_conn(s: &Sub) -> ConnId {
    match s {
        Sub::State { conn, .. } | Sub::Topic { conn, .. } | Sub::Set { conn, .. } => *conn,
    }
}

fn topic_entry_msg(topic: &str, seq: u64, payload: &[u8]) -> Vec<u8> {
    wire::encode(|e| {
        let mut t = e.init_notify().init_topic_entry();
        t.set_topic(topic);
        t.set_seq(seq);
        t.set_payload(payload);
    })
}

fn text(t: capnp::Result<capnp::text::Reader<'_>>) -> String {
    t.map(|r| r.to_str().unwrap_or_default().to_string())
        .unwrap_or_default()
}

fn bytes_of(d: &[u8]) -> Vec<u8> {
    d.to_vec()
}

fn read_fields(
    l: capnp::Result<capnp::struct_list::Reader<'_, cap::field::Owned>>,
) -> Result<Vec<(String, Val)>, String> {
    let l = l.map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for f in l.iter() {
        let name = f
            .get_name()
            .map_err(|e| e.to_string())?
            .to_str()
            .map_err(|e| e.to_string())?
            .to_string();
        let val = f.get_value().map(read_val).map_err(|e| e.to_string())?;
        out.push((name, val));
    }
    Ok(out)
}

fn read_val(v: cap::value::Reader<'_>) -> Val {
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

pub fn set_val(mut b: cap::value::Builder<'_>, v: &Val) {
    match v {
        Val::Absent => b.set_absent(()),
        Val::Text(s) => b.set_text(s.as_str()),
        Val::Int(i) => b.set_integer(*i),
        Val::Bool(x) => b.set_boolean(*x),
        Val::Float(f) => b.set_floating(*f),
    }
}

fn fill_hash(h: cap::hash::Builder<'_>, hash: &Hash, gens: &BTreeMap<String, u64>) {
    let mut l = h.init_fields(hash.len() as u32);
    for (i, (name, v)) in hash.iter().enumerate() {
        let mut f = l.reborrow().get(i as u32);
        f.set_name(name.as_str());
        f.set_generation(gens.get(name).copied().unwrap_or(0));
        set_val(f.init_value(), v);
    }
}

/// Load the service-mode overlay sidecar; a missing or malformed file means
/// "not active".
fn load_overlay_active(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v.get("active").and_then(serde_json::Value::as_bool))
        .unwrap_or(false)
}

/// Atomically persist the service-mode overlay sidecar (separate from settings TOML).
fn save_overlay_active(path: &Path, active: bool) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    }
    let body = serde_json::json!({"active": active, "name": "service"}).to_string();
    let tmp = path.with_extension("json.tmp");
    let mut file =
        std::fs::File::create(&tmp).map_err(|e| format!("creating {}: {e}", tmp.display()))?;
    file.write_all(body.as_bytes())
        .map_err(|e| format!("writing {}: {e}", tmp.display()))?;
    file.sync_all()
        .map_err(|e| format!("syncing {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("renaming {}: {e}", path.display()))?;
    if let Some(dir) = path.parent() {
        let sync_dir = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        std::fs::File::open(sync_dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| format!("syncing {}: {e}", sync_dir.display()))?;
    }
    Ok(())
}

/// A missing /data mount is degraded storage, never a factory-fresh scooter.
fn data_mounted_writable() -> bool {
    std::fs::read_to_string("/proc/mounts").is_ok_and(|mounts| {
        mounts.lines().any(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            fields.len() > 3 && fields[1] == "/data" && fields[3].split(',').any(|f| f == "rw")
        })
    })
}

fn is_credential_setting(name: &str) -> bool {
    matches!(
        name,
        "keycard.masters" | "keycard.authorized" | "keycard.phone-keys"
    )
}

fn requires_durable_setting(name: &str) -> bool {
    is_credential_setting(name) || name == "internal.trip-counter"
}

fn stage_settings(hash: &mut Hash, fields: &[(String, Val)], seed: bool) {
    for (name, value) in fields {
        if seed && !is_absent_or_empty(hash.get(name)) {
            continue;
        }
        if *value == Val::Absent {
            hash.remove(name);
        } else {
            hash.insert(name.clone(), value.clone());
        }
    }
}

fn persist_settings(hash: Hash, schema: &Schema, path: &Path) -> Result<(), String> {
    let map: BTreeMap<String, String> = hash
        .into_iter()
        .filter_map(|(k, v)| match v {
            Val::Absent => None,
            other => Some((k, other.to_string())),
        })
        .collect();
    // Establish this before saving credentials so any interrupted creation
    // fails closed rather than looking like a new scooter on the next boot.
    if map
        .iter()
        .any(|(k, v)| is_credential_setting(k) && !v.trim().is_empty())
    {
        let marker = path.with_extension("toml.provisioned");
        if !marker.exists() {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&marker)
                .map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
            if let Some(parent) = path.parent() {
                std::fs::File::open(parent)
                    .and_then(|f| f.sync_all())
                    .map_err(|e| e.to_string())?;
            }
        }
    }
    settings::save(&map, schema, path)
}

// ------------------------------------------------------------------- server --

/// Initial sleep after a persistent-spin-risk `accept()` error.
const ACCEPT_BACKOFF_INITIAL: Duration = Duration::from_millis(50);
/// Upper bound on exponential backoff between consecutive `accept()` errors.
const ACCEPT_BACKOFF_MAX: Duration = Duration::from_secs(2);
/// Minimum interval between repeated accept-error log lines.
const ACCEPT_LOG_RATE_LIMIT: Duration = Duration::from_secs(5);

/// Classification of an `accept()` error for server accept loops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AcceptErrorKind {
    /// Per-connection handshake hiccup (`EINTR`, `ECONNABORTED`, `ECONNRESET`,
    /// `EPROTO`): the listener is healthy, retry immediately.
    Transient,
    /// Persistent-spin-risk error (`EPERM`, `EAGAIN`/`WouldBlock`, `EMFILE`,
    /// `ENFILE`, `ENOBUFS`, `ENOMEM`): the listener may remain usable, but
    /// retrying without backoff risks a 100% CPU spin and `/run/log` flood.
    Backoff,
    /// Unrecoverable listener failure (`EBADF`, `EINVAL`, `ENOTSOCK`, etc.).
    Fatal,
}

pub(crate) fn classify_accept_error(err: &io::Error) -> AcceptErrorKind {
    use std::io::ErrorKind;
    if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::OutOfMemory)
        || matches!(
            err.raw_os_error(),
            Some(
                libc::EPERM
                    | libc::EAGAIN
                    | libc::EMFILE
                    | libc::ENFILE
                    | libc::ENOBUFS
                    | libc::ENOMEM
            )
        )
    {
        return AcceptErrorKind::Backoff;
    }
    if matches!(
        err.kind(),
        ErrorKind::Interrupted | ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset
    ) || matches!(
        err.raw_os_error(),
        Some(libc::EINTR | libc::ECONNABORTED | libc::ECONNRESET | libc::EPROTO)
    ) {
        return AcceptErrorKind::Transient;
    }
    AcceptErrorKind::Fatal
}

#[derive(Debug, Default)]
struct LogRateLimit {
    last_log: Option<Instant>,
    suppressed: u64,
}

impl LogRateLimit {
    /// Returns `Some(suppressed)` when a log line should be emitted at `now`,
    /// or `None` if this event falls inside the suppression window.
    fn check(&mut self, now: Instant, interval: Duration) -> Option<u64> {
        let should_log = match self.last_log {
            None => true,
            Some(last) => now.saturating_duration_since(last) >= interval,
        };
        if should_log {
            self.last_log = Some(now);
            Some(std::mem::take(&mut self.suppressed))
        } else {
            self.suppressed = self.suppressed.saturating_add(1);
            None
        }
    }

    fn reset(&mut self) {
        self.last_log = None;
        self.suppressed = 0;
    }
}

/// Exponential backoff and log rate-limiting state shared across `accept()`
/// loops (`broker::serve`, `broker::serve_tcp`, `bridge::serve_bridge`).
#[derive(Debug)]
pub(crate) struct AcceptBackoff {
    next_delay: Duration,
    backoff_log: LogRateLimit,
    transient_log: LogRateLimit,
}

impl Default for AcceptBackoff {
    fn default() -> Self {
        Self::new()
    }
}

impl AcceptBackoff {
    pub(crate) fn new() -> Self {
        Self {
            next_delay: ACCEPT_BACKOFF_INITIAL,
            backoff_log: LogRateLimit::default(),
            transient_log: LogRateLimit::default(),
        }
    }

    /// Reset backoff delay and consecutive persistent-error log state.
    pub(crate) fn reset(&mut self) {
        self.next_delay = ACCEPT_BACKOFF_INITIAL;
        self.backoff_log.reset();
    }

    /// Return the delay for this occurrence and double the next delay up to
    /// [`ACCEPT_BACKOFF_MAX`].
    fn next_backoff_delay(&mut self) -> Duration {
        let delay = self.next_delay;
        self.next_delay = delay.saturating_mul(2).min(ACCEPT_BACKOFF_MAX);
        delay
    }
}

/// Handle one `listener.incoming()` result:
/// - `Ok(stream)` resets backoff state and returns `Ok(Some(stream))`.
/// - Transient handshake errors (`EINTR`, `ECONNABORTED`, `ECONNRESET`,
///   `EPROTO`) reset backoff, rate-limit debug logging, and return `Ok(None)`
///   for an immediate retry.
/// - Persistent-spin-risk errors (`EPERM`, `EAGAIN`/`WouldBlock`, `EMFILE`,
///   `ENFILE`, `ENOBUFS`, `ENOMEM`) apply exponential backoff (`50ms` doubling
///   up to `2s`), rate-limit `log::warn!` (first consecutive occurrence and at
///   most once per `5s` thereafter with suppressed count), and return `Ok(None)`.
/// - All other errors (e.g., `EBADF`, `EINVAL`) are fatal and return `Err(e)`.
pub(crate) fn accept_or_backoff<T>(
    res: io::Result<T>,
    label: &str,
    backoff: &mut AcceptBackoff,
) -> io::Result<Option<T>> {
    accept_or_backoff_impl(
        res,
        label,
        backoff,
        Instant::now(),
        std::thread::sleep,
        |level, args| log::log!(level, "{args}"),
    )
}

fn accept_or_backoff_impl<T, S, L>(
    res: io::Result<T>,
    label: &str,
    backoff: &mut AcceptBackoff,
    now: Instant,
    sleep: S,
    emit_log: L,
) -> io::Result<Option<T>>
where
    S: FnOnce(Duration),
    L: FnOnce(log::Level, std::fmt::Arguments<'_>),
{
    match res {
        Ok(stream) => {
            backoff.reset();
            Ok(Some(stream))
        }
        Err(e) => match classify_accept_error(&e) {
            AcceptErrorKind::Transient => {
                backoff.reset();
                if let Some(suppressed) = backoff.transient_log.check(now, ACCEPT_LOG_RATE_LIMIT) {
                    if suppressed == 0 {
                        emit_log(
                            log::Level::Debug,
                            format_args!("{label} transient accept error: {e}"),
                        );
                    } else {
                        emit_log(
                            log::Level::Debug,
                            format_args!(
                                "{label} transient accept error ({suppressed} suppressed): {e}"
                            ),
                        );
                    }
                }
                Ok(None)
            }
            AcceptErrorKind::Backoff => {
                let delay = backoff.next_backoff_delay();
                if let Some(suppressed) = backoff.backoff_log.check(now, ACCEPT_LOG_RATE_LIMIT) {
                    if suppressed == 0 {
                        emit_log(
                            log::Level::Warn,
                            format_args!("{label} accept error (backing off {delay:?}): {e}"),
                        );
                    } else {
                        emit_log(
                            log::Level::Warn,
                            format_args!(
                                "{label} accept error (backing off {delay:?}, {suppressed} suppressed): {e}"
                            ),
                        );
                    }
                }
                sleep(delay);
                Ok(None)
            }
            AcceptErrorKind::Fatal => Err(e),
        },
    }
}

/// Serve connections until the listener encounters a fatal error.
///
/// The caller seeds the settings capability *before* this is called and binds
/// the socket after that, so a client that can connect can never observe an
/// unseeded settings state (the settings state-ready barrier).
pub fn serve(broker: Arc<Broker>, listener: UnixListener) -> io::Result<()> {
    let mut backoff = AcceptBackoff::new();
    for stream in listener.incoming() {
        let Some(s) = accept_or_backoff(stream, "scootie-broker: Unix", &mut backoff)? else {
            continue;
        };
        let b = broker.clone();
        std::thread::spawn(move || serve_conn(b, s));
    }
    Ok(())
}

/// Serve the **cross-board bridge** (UDS↔TCP): a TCP listener whose every
/// accepted connection is one bus connection to this broker, carrying the
/// *same* Cap'n Proto envelope the Unix path carries. The peer's bridge
/// (`bridge::serve_bridge`) tunnels its local UDS clients here; local callers
/// continue using the Unix socket unchanged.
pub fn serve_tcp(broker: Arc<Broker>, listener: TcpListener) -> io::Result<()> {
    let mut backoff = AcceptBackoff::new();
    for stream in listener.incoming() {
        let Some(s) = accept_or_backoff(stream, "scootie-broker: TCP", &mut backoff)? else {
            continue;
        };
        let b = broker.clone();
        std::thread::spawn(move || serve_conn(b, s));
    }
    Ok(())
}

/// A byte stream the broker can serve the bus over. The local Unix socket and
/// the TCP bridge link share the same schema and envelope; only the underlying
/// stream type differs.
pub trait Transport: Read + Write + Send + 'static {
    fn try_clone_transport(&self) -> std::io::Result<Self>
    where
        Self: Sized;
    /// Close the socket from the writer side so a slow reader's blocked
    /// `write` is interrupted and the connection tears down.
    fn shutdown_transport(&self) -> std::io::Result<()>;
    fn set_write_timeout_transport(&self, timeout: Option<Duration>) -> std::io::Result<()>;
    /// Non-blocking check for peer hangup/error so a connection parked in a
    /// blocking wait (`QueueReceive`/`RpcCall` with `deadline_ms == 0`) still
    /// notices a dead peer and releases its threads.
    fn peer_closed(&self) -> bool;
}

fn poll_peer_closed(fd: std::os::fd::RawFd) -> bool {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLRDHUP,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
    rc > 0
        && (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLRDHUP | libc::POLLNVAL)) != 0
}

impl Transport for UnixStream {
    fn try_clone_transport(&self) -> std::io::Result<Self> {
        self.try_clone()
    }

    fn shutdown_transport(&self) -> std::io::Result<()> {
        self.shutdown(Shutdown::Both)
    }

    fn set_write_timeout_transport(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.set_write_timeout(timeout)
    }

    fn peer_closed(&self) -> bool {
        poll_peer_closed(self.as_raw_fd())
    }
}

impl Transport for std::net::TcpStream {
    fn try_clone_transport(&self) -> std::io::Result<Self> {
        self.try_clone()
    }

    fn shutdown_transport(&self) -> std::io::Result<()> {
        self.shutdown(Shutdown::Both)
    }

    fn set_write_timeout_transport(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        self.set_write_timeout(timeout)
    }

    fn peer_closed(&self) -> bool {
        poll_peer_closed(self.as_raw_fd())
    }
}

/// Bind a Unix socket.
///
/// A socket file left behind by a crashed broker is replaced. A socket file that
/// still **answers** belongs to a live broker and is never stolen: silently
/// unlinking it would hijack another process's bus (two runs sharing one socket
/// path made the harness corpus flaky). The caller gets `AddrInUse` instead, so
/// a collision is loud, not a wrong-broker pass.
pub fn bind(path: &Path) -> std::io::Result<UnixListener> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if path.exists() {
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                format!("{} is already served by a live broker", path.display()),
            ));
        }
        std::fs::remove_file(path)?;
    }
    UnixListener::bind(path)
}

/// Serve one bus connection over any transport. The read side drives
/// `dispatch`; a writer thread drains the connection's outbound channel, so a
/// blocking operation (queue receive, RPC) never holds the lock while the
/// socket is being written to.
fn serve_conn<S: Transport>(broker: Arc<Broker>, stream: S) {
    let (conn, rx) = broker.connect();
    let write_stream = match stream.try_clone_transport() {
        Ok(s) => s,
        Err(_) => {
            broker.disconnect(conn);
            return;
        }
    };
    let _ = write_stream.set_write_timeout_transport(Some(WRITE_TIMEOUT));
    let writer_broker = broker.clone();
    let writer = std::thread::spawn(move || {
        let mut w = BufWriter::new(write_stream);
        loop {
            // A queued message can still be flushed after the flag is raised;
            // the loop then drains whatever is already buffered and closes.
            if rx.overflowed() || w.get_ref().peer_closed() {
                break;
            }
            match rx.recv_timeout(WRITER_POLL) {
                Ok(bytes) => {
                    if w.write_all(&bytes).is_err() || w.flush().is_err() {
                        break;
                    }
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        // Unblock both a blocked reader and any in-flight blocking dispatch
        // (e.g. QueueReceive / RpcCall with deadline_ms == 0).
        writer_broker.disconnect(conn);
        // Unblock the reader side on the same socket: without this a client
        // that stopped reading would keep the connection open forever.
        let _ = w.get_ref().shutdown_transport();
    });
    let mut r = BufReader::new(stream);
    while let Ok(Some(msg)) = wire::read(&mut r) {
        broker.dispatch(conn, &msg);
    }
    broker.disconnect(conn);
    let _ = writer.join();
}

#[cfg(test)]
#[path = "../tests/unit/broker.rs"]
mod tests;
