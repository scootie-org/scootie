//! Request dispatch, state/queue/topic/set/fault handlers, and transactions.

use std::collections::VecDeque;
use std::time::Instant;

use capnp::message::Reader;
use capnp::serialize::OwnedSegments;

use super::settings_store::intercept_settings_overlay;
use super::state::{
    apply_decoded_ops, apply_push, encode_push_response, error_response_msg, ok_response_msg,
    payload_response_msg, queue_ready_msg, topic_entry_msg, ConnId, DecodedOp, Inner, QueueWaiter,
    Sub, MAX_PAYLOAD_BYTES, QUEUE_MAX_ITEMS,
};
use super::value::{bytes_of, fill_hash, read_fields, text, Val};
use super::Broker;
use crate::bus_capnp as cap;
use crate::state_keys_capnp::StateKey;
use crate::wire;

impl Broker {
    /// Handle one inbound message on `conn`. All operations complete without
    /// blocking: bounded/unbounded `QueueReceive`, routed `RpcCall`, and
    /// disk-backed settings persistence resolve asynchronously via the reactor
    /// timer sweep, `ReactorWake`, or the dedicated `settings-writer` thread.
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
                    crate::sys::checked_deadline_ms(
                        Instant::now(),
                        x.get_ttl_millis(),
                        crate::sys::MAX_DEADLINE_MS,
                    ),
                );
                self.reply_ok_locked(&inner, conn, id);
            }
            Ok(cap::request::Which::QueueSend(Ok(q))) => {
                let payload = bytes_of(q.get_payload().unwrap_or_default());
                if payload.len() > MAX_PAYLOAD_BYTES {
                    return self.reply_err(conn, id, "queue payload too large");
                }
                let queue_name = text(q.get_queue());
                let mut inner = self.inner.lock();
                if let Some(waiter) = inner.pop_live_queue_waiter(&queue_name, Instant::now()) {
                    inner.send(waiter.conn, payload_response_msg(waiter.req_id, &payload));
                    return self.reply_ok_locked(&inner, conn, id);
                }
                let queue = inner.queues.entry(queue_name.clone()).or_default();
                if queue.len() >= QUEUE_MAX_ITEMS {
                    return self.reply_err_locked(&inner, conn, id, "queue full");
                }
                queue.push_back(payload);
                inner.emit_queue_ready(&queue_name);
                self.reply_ok_locked(&inner, conn, id);
            }
            Ok(cap::request::Which::QueueSend(Err(_))) => {
                self.reply_err(conn, id, "bad queue send");
            }
            Ok(cap::request::Which::QueueReceive(Ok(q))) => {
                self.on_queue_receive(
                    conn,
                    id,
                    text(q.get_queue()),
                    q.get_deadline_millis(),
                    q.get_try_once(),
                );
            }
            Ok(cap::request::Which::QueueReceive(Err(_))) => {
                self.reply_err(conn, id, "bad queue receive");
            }
            Ok(cap::request::Which::QueueSubscribe(q)) => {
                let queue = text(q);
                let mut inner = self.inner.lock();
                inner.add_sub(Sub::Queue {
                    conn,
                    queue: queue.clone(),
                });
                self.reply_ok_locked(&inner, conn, id);
                if inner
                    .queues
                    .get(&queue)
                    .is_some_and(|items| !items.is_empty())
                {
                    inner.send(conn, queue_ready_msg(&queue));
                }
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
                let call_id = rep.get_call_id();
                let payload = bytes_of(rep.get_payload().unwrap_or_default());
                let mut inner = self.inner.lock();
                if let Some(p) = inner.pending.get(&call_id) {
                    if p.handler != conn {
                        return self.reply_err_locked(
                            &inner,
                            conn,
                            id,
                            "rpc reply from non-handler connection",
                        );
                    }
                }
                if payload.len() > MAX_PAYLOAD_BYTES {
                    if let Some(p) = inner.pending.remove(&call_id) {
                        inner.send(
                            p.caller,
                            error_response_msg(p.req_id, "rpc reply payload too large"),
                        );
                    }
                    return self.reply_err_locked(&inner, conn, id, "rpc reply payload too large");
                }
                if let Some(p) = inner.pending.remove(&call_id) {
                    let err = text(rep.get_error());
                    let bytes = if err.is_empty() {
                        payload_response_msg(p.req_id, &payload)
                    } else {
                        error_response_msg(p.req_id, &err)
                    };
                    inner.send(p.caller, bytes);
                }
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
            Ok(cap::request::Which::Reserved23(())) => {
                self.reply_err(conn, id, "unknown request variant");
            }
        }
    }

    // ------------------------------------------------------------------- state

    fn on_push(&self, conn: ConnId, id: u64, p: cap::push::Reader<'_>, seed: bool) {
        let key = match p.get_key() {
            Ok(k) => k,
            Err(_) => return self.reply_err(conn, id, "bad key"),
        };
        let mut fields = match read_fields(p.get_fields()) {
            Ok(f) => f,
            Err(e) => return self.reply_err(conn, id, &e),
        };
        let mut inner = self.inner.lock();
        // Validate settings writes at the boundary: reject unknown/malformed fields.
        if key == StateKey::Settings {
            if !inner.settings_ready {
                return self.reply_err_locked(&inner, conn, id, "settings not ready");
            }
            for (k, v) in &fields {
                let res = if *v == Val::Absent {
                    inner.schema.validate_delete(k)
                } else {
                    inner.schema.validate(k, &v.to_string())
                };
                if let Err(e) = res {
                    return self.reply_err_locked(&inner, conn, id, &e.to_string());
                }
            }
            let durable = fields.iter().any(|(name, _)| inner.schema.is_durable(name));
            if self.settings_file.is_some() {
                // Serialize all file-backed settings writes on the writer thread
                // in FIFO order alongside overlays and durable fsyncs.
                self.enqueue_settings_push(&inner, conn, id, fields, seed, durable);
                return;
            }
        }

        let mut candidate_overlay = inner.overlay.clone();
        if key == StateKey::Settings {
            let _ = intercept_settings_overlay(
                &inner.schema,
                &mut candidate_overlay,
                &mut fields,
                seed,
            );
        }

        inner.overlay = candidate_overlay;
        inner.expire_now(key);
        let delta = apply_push(&mut inner, key, fields, seed);
        let bytes = encode_push_response(id, seed, &delta);
        inner.emit_state_delta(key, &delta);
        inner.send(conn, bytes);
    }

    // ------------------------------------------------------------------- queue

    fn on_queue_receive(
        &self,
        conn: ConnId,
        id: u64,
        queue: String,
        deadline_ms: u64,
        try_once: bool,
    ) {
        let mut inner = self.inner.lock();
        if !inner.conns.contains_key(&conn) {
            return;
        }
        if let Some(item) = inner.queues.get_mut(&queue).and_then(|q| q.pop_front()) {
            if inner.queues.get(&queue).is_some_and(VecDeque::is_empty) {
                inner.queues.remove(&queue);
            }
            return inner.send(conn, payload_response_msg(id, &item));
        }
        if try_once {
            return inner.send(conn, error_response_msg(id, "queue empty"));
        }
        let deadline = if deadline_ms == 0 {
            None
        } else {
            Some(crate::sys::checked_deadline_ms(
                Instant::now(),
                deadline_ms,
                crate::sys::MAX_DEADLINE_MS,
            ))
        };
        inner
            .queue_waiters
            .entry(queue)
            .or_default()
            .push_back(QueueWaiter {
                conn,
                req_id: id,
                deadline,
            });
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
        inner.send(conn, ok_response_msg(id));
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
        let mut inner = self.inner.lock();
        // Decode and validate every op once before mutating any state: an
        // invalid key, bad payload, or rejected settings write aborts the whole
        // batch cleanly (including any staged overlay base updates).
        let mut touches_settings = false;
        let mut durable = false;
        let mut decoded = Vec::with_capacity(ops.len() as usize);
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
                    decoded.push(DecodedOp::Expire {
                        key,
                        ttl_ms: x.get_ttl_millis(),
                    });
                }
                Ok(cap::op::Which::Push(p)) | Ok(cap::op::Which::SeedIfAbsent(p)) => {
                    let seed = matches!(op.which(), Ok(cap::op::Which::SeedIfAbsent(_)));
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
                            let res = if *v == Val::Absent {
                                inner.schema.validate_delete(k)
                            } else {
                                inner.schema.validate(k, &v.to_string())
                            };
                            if let Err(e) = res {
                                return self.reply_err_locked(&inner, conn, id, &e.to_string());
                            }
                        }
                        touches_settings = true;
                        durable |= fields.iter().any(|(name, _)| inner.schema.is_durable(name));
                    }
                    decoded.push(DecodedOp::StateWrite { key, fields, seed });
                }
                Ok(cap::op::Which::TopicPublish(tp)) => {
                    let tp = match tp {
                        Ok(tp) => tp,
                        Err(_) => {
                            return self.reply_err_locked(&inner, conn, id, "bad topic publish")
                        }
                    };
                    let payload = bytes_of(tp.get_payload().unwrap_or_default());
                    if payload.len() > MAX_PAYLOAD_BYTES {
                        return self.reply_err_locked(&inner, conn, id, "topic payload too large");
                    }
                    decoded.push(DecodedOp::TopicPublish {
                        topic: text(tp.get_topic()),
                        payload,
                        max_len: Some(tp.get_max_len()).filter(|m| *m > 0),
                    });
                }
                Ok(cap::op::Which::SetAdd(Ok(s))) => {
                    decoded.push(DecodedOp::SetAdd {
                        set: text(s.get_set()),
                        member: text(s.get_member()),
                    });
                }
                Ok(cap::op::Which::SetRemove(Ok(s))) => {
                    decoded.push(DecodedOp::SetRemove {
                        set: text(s.get_set()),
                        member: text(s.get_member()),
                    });
                }
                Ok(cap::op::Which::FaultRaise(Ok(f))) => {
                    decoded.push(DecodedOp::FaultRaise {
                        group: text(f.get_group()),
                        code: text(f.get_code()),
                    });
                }
                Ok(cap::op::Which::FaultClear(Ok(f))) => {
                    decoded.push(DecodedOp::FaultClear {
                        group: text(f.get_group()),
                        code: text(f.get_code()),
                    });
                }
                Ok(cap::op::Which::SetAdd(Err(_)))
                | Ok(cap::op::Which::SetRemove(Err(_)))
                | Ok(cap::op::Which::FaultRaise(Err(_)))
                | Ok(cap::op::Which::FaultClear(Err(_))) => {
                    return self.reply_err_locked(&inner, conn, id, "bad transaction op");
                }
            }
        }

        if touches_settings && self.settings_file.is_some() {
            // Serialize all file-backed settings transactions on the writer
            // thread in FIFO order alongside settings pushes and overlays.
            self.enqueue_settings_transaction(&inner, conn, id, decoded, durable);
            return;
        }

        if touches_settings {
            let mut candidate_overlay = inner.overlay.clone();
            for op in &mut decoded {
                if let DecodedOp::StateWrite {
                    key: StateKey::Settings,
                    fields,
                    seed,
                } = op
                {
                    let _ = intercept_settings_overlay(
                        &inner.schema,
                        &mut candidate_overlay,
                        fields,
                        *seed,
                    );
                }
            }
            inner.overlay = candidate_overlay;
        }
        let _ = apply_decoded_ops(&mut inner, decoded);
        inner.send(conn, ok_response_msg(id));
    }

    // ----------------------------------------------------------------- replies

    pub(super) fn reply_ok_locked(&self, inner: &Inner, conn: ConnId, id: u64) {
        inner.send(conn, ok_response_msg(id));
    }

    pub(super) fn reply_err(&self, conn: ConnId, id: u64, msg: &str) {
        let inner = self.inner.lock();
        self.reply_err_locked(&inner, conn, id, msg);
    }

    pub(super) fn reply_err_locked(&self, inner: &Inner, conn: ConnId, id: u64, msg: &str) {
        inner.send(conn, error_response_msg(id, msg));
    }
}
