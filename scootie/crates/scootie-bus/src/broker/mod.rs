//! The `scootie-broker` state machine and its socket server.
//!
//! The broker is the single owner of all state and of the clock: every atomic
//! operation (`Fault.raise/clear`, `State.seedIfAbsent`,
//! `Transaction`) is one call applied under one lock,
//! and change-detection happens here so an unchanged value emits nothing.

mod dispatch;
mod rpc;
mod server;
mod settings_store;
mod state;
mod value;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;

use crate::settings::Schema;

use state::{sub_conn, Conn, Inner, OutboundState};

pub(crate) use server::{accept_or_backoff, AcceptBackoff};
pub use server::{bind, serve, serve_tcp, Transport};
pub use state::{ConnId, Outbound};
pub use value::{field_bool, field_text, field_u64, set_val, Hash, Val};

#[cfg(test)]
use std::io::{self, Write};
#[cfg(test)]
use std::os::unix::net::UnixStream;
#[cfg(test)]
use std::sync::{mpsc, Arc};
#[cfg(test)]
use std::time::Instant;

#[cfg(test)]
use crate::bus_capnp as cap;
#[cfg(test)]
use crate::settings;
#[cfg(test)]
use crate::state_keys_capnp::StateKey;
#[cfg(test)]
use crate::wire;
#[cfg(test)]
use server::{accept_or_backoff_impl, classify_accept_error, serve_conn, AcceptErrorKind};
#[cfg(test)]
use settings_store::save_overlay_active;
#[cfg(test)]
use state::{MAX_PAYLOAD_BYTES, OUTBOUND_MAX_BYTES, QUEUE_MAX_ITEMS, TOPIC_DEFAULT_MAX_LEN};

pub struct Broker {
    inner: Mutex<Inner>,
    // Serialize settings writers without holding up live vehicle state while
    // the persistence device completes a write/fsync. Always lock before inner.
    settings_writer: Mutex<()>,
    next_conn: AtomicU64,
    next_call: AtomicU64,
    next_waiter: AtomicU64,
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
                queue_waiters: HashMap::new(),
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
            next_conn: AtomicU64::new(1),
            next_call: AtomicU64::new(1),
            next_waiter: AtomicU64::new(1),
            settings_file,
        }
    }

    pub fn settings_ready(&self) -> bool {
        self.inner.lock().settings_ready
    }

    // ------------------------------------------------------------ connections

    /// Register a connection; the returned receiver yields every byte blob the
    /// broker wants written to that connection (responses and notifications).
    /// The queue is bounded by bytes and message count.
    pub fn connect(&self) -> (ConnId, Outbound) {
        let conn = self.next_conn.fetch_add(1, Ordering::Relaxed);
        let outbound = OutboundState::new();
        self.inner.lock().conns.insert(
            conn,
            Conn {
                outbound: outbound.clone(),
            },
        );
        (conn, Outbound { state: outbound })
    }

    pub fn disconnect(&self, conn: ConnId) {
        let mut inner = self.inner.lock();
        if let Some(c) = inner.conns.remove(&conn) {
            c.outbound.close();
        }
        inner.subs.retain(|s| sub_conn(s) != conn);
        inner.handlers.retain(|_, c| *c != conn);
        // Drop only this connection's queue waiters (dropping `tx` wakes them
        // immediately with `Disconnected`).
        inner.queue_waiters.retain(|_, waiters| {
            waiters.retain(|w| w.conn != conn);
            !waiters.is_empty()
        });
        // Wake only pending RPCs whose caller or handler was `conn`.
        let mut failed_handlers = Vec::new();
        inner.pending.retain(|_, p| {
            if p.caller == conn {
                return false;
            }
            if p.handler == conn {
                failed_handlers.push(p.tx.clone());
                return false;
            }
            true
        });
        for tx in failed_handlers {
            let _ = tx.try_send((Vec::new(), "rpc handler disconnected".to_string()));
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/broker.rs"]
mod tests;
