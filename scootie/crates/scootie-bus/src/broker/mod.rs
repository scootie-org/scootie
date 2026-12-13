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
use std::thread;
use std::time::Instant;

use parking_lot::Mutex;

use crate::settings::Schema;

use settings_store::{spawn_settings_writer, WriterQueue};
use state::{error_response_msg, Conn, Inner, OutboundState, ReactorWake};

pub use server::{
    bind, serve, serve_listeners, serve_tcp, serve_tcp_until, serve_until, MAX_CONNECTIONS,
};
pub(crate) use server::{classify_accept_error, AcceptBackoff, AcceptErrorKind, LogRateLimit};
pub use settings_store::StoreError;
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
    inner: Arc<Mutex<Inner>>,
    // Serializes background settings disk I/O (and boot seeding) without
    // holding up live vehicle state or the epoll reactor thread.
    settings_writer: Arc<Mutex<()>>,
    writer_queue: Option<Arc<WriterQueue>>,
    writer_thread: Mutex<Option<thread::JoinHandle<()>>>,
    next_conn: AtomicU64,
    next_call: AtomicU64,
    settings_file: Option<PathBuf>,
}

impl Broker {
    pub fn new(schema: Schema, settings_file: PathBuf) -> Broker {
        Self::build(schema, Some(settings_file))
    }

    /// Create an in-memory broker with no settings file or background writer
    /// thread (useful for tests and ephemeral buses).
    pub fn new_in_memory(schema: Schema) -> Broker {
        Self::build(schema, None)
    }

    fn build(schema: Schema, settings_file: Option<PathBuf>) -> Broker {
        let inner = Arc::new(Mutex::new(Inner {
            state: HashMap::new(),
            gens: HashMap::new(),
            next_generation: 0,
            expiry: HashMap::new(),
            queues: HashMap::new(),
            queue_waiters: HashMap::new(),
            topics: HashMap::new(),
            sets: HashMap::new(),
            state_all_subs: HashMap::new(),
            state_field_subs: HashMap::new(),
            topic_subs: HashMap::new(),
            set_subs: HashMap::new(),
            queue_subs: HashMap::new(),
            conn_subs: HashMap::new(),
            conns: HashMap::new(),
            handlers: HashMap::new(),
            pending: HashMap::new(),
            schema,
            settings_ready: false,
            seeded_fields: 0,
            overlay: None,
            data_store_fault: false,
        }));
        let settings_writer = Arc::new(Mutex::new(()));
        let (writer_queue, writer_thread) = match &settings_file {
            Some(path) => {
                let q = WriterQueue::new();
                let handle = spawn_settings_writer(
                    Arc::clone(&inner),
                    Arc::clone(&settings_writer),
                    path.clone(),
                    Arc::clone(&q),
                );
                if handle.is_some() {
                    (Some(q), handle)
                } else {
                    (None, None)
                }
            }
            None => (None, None),
        };
        Broker {
            inner,
            settings_writer,
            writer_queue,
            writer_thread: Mutex::new(writer_thread),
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
        inner.remove_conn_subs(conn);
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

    /// Whether `conn` has any pending async broker reply (in-flight routed RPC,
    /// queued `QueueReceive` waiter, or queued/in-flight settings-writer job).
    pub(super) fn has_pending_replies(&self, conn: ConnId) -> bool {
        {
            let inner = self.inner.lock();
            if inner.pending.values().any(|p| p.caller == conn) {
                return true;
            }
            if inner
                .queue_waiters
                .values()
                .any(|waiters| waiters.iter().any(|w| w.conn == conn))
            {
                return true;
            }
        }
        self.writer_queue
            .as_ref()
            .is_some_and(|q| q.has_pending_for(conn))
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        if let Some(q) = &self.writer_queue {
            q.shutdown();
        }
        if let Some(handle) = self.writer_thread.lock().take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/broker.rs"]
mod tests;
