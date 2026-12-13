//! Routed RPC calls and the broker-owned settings overlay RPC.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use parking_lot::MutexGuard;

use super::settings_store::StoreError;
use super::state::{ok_response_msg, ConnId, Inner, PendingCall};
use super::value::{bytes_of, text};
use super::Broker;
use crate::bus_capnp as cap;
use crate::settings;
use crate::wire;

impl Broker {
    pub(super) fn on_rpc_call(&self, conn: ConnId, id: u64, c: cap::rpc_call::Reader<'_>) {
        let method = text(c.get_method());
        let payload = bytes_of(c.get_payload().unwrap_or_default());
        let deadline_ms = c.get_deadline_millis();

        let mut inner = self.inner.lock();
        if method == settings::OVERLAY_METHOD {
            return self.on_overlay_rpc(conn, id, &payload, &mut inner);
        }
        let handler = match inner.handlers.get(&method) {
            Some(h) => *h,
            None => {
                return self.reply_err_locked(&inner, conn, id, &format!("no handler for {method}"))
            }
        };
        let call_id = self.next_call.fetch_add(1, Ordering::Relaxed);
        let deadline = if deadline_ms == 0 {
            None
        } else {
            Some(Instant::now() + Duration::from_millis(deadline_ms))
        };
        inner.pending.insert(
            call_id,
            PendingCall {
                caller: conn,
                req_id: id,
                handler,
                deadline,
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
    }

    /// `settings:overlay` — broker-owned RPC for applying or clearing a
    /// schema-defined overlay (`apply:<name>` / `clear:<name>`). The reply is
    /// empty on success and deferred until the background writer finishes.
    fn on_overlay_rpc(
        &self,
        conn: ConnId,
        id: u64,
        payload: &[u8],
        inner: &mut MutexGuard<'_, Inner>,
    ) {
        let cmd = String::from_utf8_lossy(payload);
        let trimmed = cmd.trim();
        let waiter = Some((conn, ok_response_msg(id)));
        let result = if let Some(name) = trimmed.strip_prefix("apply:") {
            self.apply_overlay_named(name, inner, waiter)
        } else if let Some(name) = trimmed.strip_prefix("clear:") {
            self.clear_overlay_named(name, inner, waiter)
        } else {
            Err(StoreError::UnknownOverlayCommand(trimmed.to_string()))
        };
        if let Err(e) = result {
            self.reply_err_locked(inner, conn, id, &e.to_string());
        }
    }
}
