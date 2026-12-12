//! Routed RPC calls and broker-owned built-in RPCs (navigation, saved
//! locations, and service-mode overlay).

use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use parking_lot::MutexGuard;

use super::state::{apply_push, ConnId, Inner, PendingCall};
use super::value::{bytes_of, diff_hash, text};
use super::Broker;
use crate::bus_capnp as cap;
use crate::settings;
use crate::state_keys_capnp::StateKey;
use crate::wire;

impl Broker {
    pub(super) fn on_rpc_call(&self, conn: ConnId, id: u64, c: cap::rpc_call::Reader<'_>) {
        let method = text(c.get_method());
        let payload = bytes_of(c.get_payload().unwrap_or_default());
        let deadline_ms = c.get_deadline_millis();
        let writes_settings = method == settings::OVERLAY_METHOD
            || (crate::nav::is_builtin(&method) && !crate::nav::is_navigation(&method));
        let _writer = writes_settings.then(|| self.settings_writer.lock());

        let (call_id, rx) = {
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
                    return self.reply_err_locked(
                        &inner,
                        conn,
                        id,
                        &format!("no handler for {method}"),
                    )
                }
            };
            let call_id = self.next_call.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = mpsc::sync_channel(1);
            inner.pending.insert(
                call_id,
                PendingCall {
                    caller: conn,
                    handler,
                    tx,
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
            (call_id, rx)
        };

        let deadline = if deadline_ms == 0 {
            None
        } else {
            Some(Instant::now() + Duration::from_millis(deadline_ms))
        };

        let wait_res = match deadline {
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(d) => {
                let now = Instant::now();
                if now >= d {
                    Err(RecvTimeoutError::Timeout)
                } else {
                    rx.recv_timeout(d - now)
                }
            }
        };

        let mut inner = self.inner.lock();
        inner.pending.remove(&call_id);
        if !inner.conns.contains_key(&conn) {
            return;
        }
        let reply = match wait_res {
            Ok(reply) => Some(reply),
            Err(RecvTimeoutError::Timeout) => rx.try_recv().ok(),
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let bytes = match reply {
            Some((payload, err)) => wire::encode(|e| {
                let mut r = e.init_response();
                r.set_id(id);
                if err.is_empty() {
                    r.set_ok(true);
                    r.reborrow().set_payload(payload.as_slice());
                } else {
                    r.set_ok(false);
                    r.set_error(err.as_str());
                }
            }),
            None => wire::encode(|e| {
                let mut r = e.init_response();
                r.set_id(id);
                r.set_ok(false);
                r.set_error("rpc deadline exceeded");
            }),
        };
        inner.send(conn, bytes);
    }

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
}
