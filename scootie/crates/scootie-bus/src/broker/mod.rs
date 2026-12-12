//! The `scootie-broker` state machine and its single-thread `epoll` socket
//! reactor.
//!
//! The broker is the single owner of all state and of the clock: every atomic
//! operation (`Fault.raise/clear`, `State.seedIfAbsent`, `Transaction`) is one
//! call applied under one lock, and change-detection happens here so an
//! unchanged value emits nothing.

mod dispatch;
mod rpc;
mod server;
mod settings_store;
mod state;
mod value;

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use parking_lot::Mutex;

use crate::settings::Schema;

use state::{error_response_msg, sub_conn, Conn, Inner, OutboundState, ReactorWake};

pub use server::{
    bind, serve, serve_listeners, serve_tcp, serve_tcp_until, serve_until, MAX_CONNECTIONS,
};
pub(crate) use server::{classify_accept_error, AcceptBackoff, AcceptErrorKind, LogRateLimit};
pub use state::{ConnId, Outbound};
pub use value::{field_bool, field_text, field_u64, set_val, Hash, Val};

#[cfg(test)]
use std::io::Write;
#[cfg(test)]
use std::os::unix::net::UnixStream;
#[cfg(test)]
use std::sync::mpsc;

#[cfg(test)]
use crate::bus_capnp as cap;
#[cfg(test)]
use crate::settings;
#[cfg(test)]
use crate::state_keys_capnp::StateKey;
#[cfg(test)]
use crate::wire;
#[cfg(test)]
use server::{accept_or_backoff, accept_or_backoff_impl};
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
            settings_file,
        }
    }

    pub fn settings_ready(&self) -> bool {
        self.inner.lock().settings_ready
    }

    // ------------------------------------------------------------ connections

    /// Register an in-process connection; the returned [`Outbound`] receiver
    /// yields every byte blob the broker writes to that connection (responses
    /// and notifications). The queue is bounded by bytes and message count.
    pub fn try_connect(&self) -> io::Result<(ConnId, Outbound)> {
        let (conn, outbound) = self.connect_with_wake(None)?;
        Ok((conn, Outbound { state: outbound }))
    }

    fn connect_with_wake(
        &self,
        reactor_wake: Option<Arc<ReactorWake>>,
    ) -> io::Result<(ConnId, Arc<OutboundState>)> {
        let conn = self.next_conn.fetch_add(1, Ordering::Relaxed);
        let outbound = OutboundState::new(reactor_wake)?;
        self.inner.lock().conns.insert(
            conn,
            Conn {
                id: conn,
                outbound: Arc::clone(&outbound),
            },
        );
        Ok((conn, outbound))
    }

    pub fn disconnect(&self, conn: ConnId) {
        let mut inner = self.inner.lock();
        if let Some(c) = inner.conns.remove(&conn) {
            c.outbound.close(conn);
        }
        inner.subs.retain(|s| sub_conn(s) != conn);
        inner.handlers.retain(|_, c| *c != conn);
        inner.queue_waiters.retain(|_, waiters| {
            waiters.retain(|w| w.conn != conn);
            !waiters.is_empty()
        });
        let mut failed_callers = Vec::new();
        inner.pending.retain(|_, p| {
            if p.caller == conn {
                return false;
            }
            if p.handler == conn {
                failed_callers.push((p.caller, p.req_id));
                return false;
            }
            true
        });
        for (caller, req_id) in failed_callers {
            inner.send(
                caller,
                error_response_msg(req_id, "rpc handler disconnected"),
            );
        }
    }

    /// Sweep expired state keys, timed-out queue waiters, and timed-out RPC
    /// calls. Returns the earliest remaining deadline (`None` when idle).
    pub(crate) fn sweep_timers(&self) -> Option<Instant> {
        self.inner.lock().sweep_timers_at(Instant::now())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/broker.rs"]
mod tests;
