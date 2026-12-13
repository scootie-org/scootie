//! Composable bus capability traits implemented for [`Client`] and
//! [`MirroredClient`].
//!
//! Downstream services compose only the capability bounds they need (e.g.
//! `StateBus + QueueBus + FaultBus`) rather than maintaining duplicate crate-local
//! `Bus` traits and boilerplate impls.

use std::collections::BTreeSet;

use crate::broker::{Hash, Val};
use crate::client::{BusError, Client, Invoke, Notification, Op, TaggedMessage};
use crate::mirror::MirroredClient;
use crate::state_keys_capnp::StateKey;
use crate::Origin;

/// Broker readiness status: `(settings_ready, seeded_fields)`.
pub type BrokerStatus = (bool, u32);

/// Keyed state hash reads, writes, and TTL expiry.
pub trait StateBus {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError>;

    /// Uncached broker `state_get` for callers requiring strict linearizability
    /// with an immediately preceding write. Defaults to [`StateBus::state_get`]
    /// for direct clients and test doubles; overridden on [`MirroredClient`].
    fn state_get_fresh(&mut self, key: StateKey) -> Result<Hash, BusError> {
        self.state_get(key)
    }

    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, BusError>;

    fn state_expire(&mut self, key: StateKey, ttl_ms: u64) -> Result<(), BusError> {
        let _ = (key, ttl_ms);
        Ok(())
    }

    /// Read a single state field rendered as text. Defaults to reading the
    /// full hash; overridden on [`MirroredClient`] so field-subset
    /// subscriptions serve from memory without a round-trip.
    fn get_field(&mut self, key: StateKey, field: &str) -> Result<Option<String>, BusError> {
        Ok(self.state_get(key)?.get(field).map(ToString::to_string))
    }
}

/// FIFO queue send, blocking receive, and non-blocking `try_receive`.
pub trait QueueBus {
    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError>;

    fn queue_send_tagged(
        &mut self,
        queue: &str,
        origin: Origin,
        payload: &[u8],
    ) -> Result<(), BusError> {
        let _ = origin;
        self.queue_send(queue, payload)
    }

    fn queue_receive(&mut self, queue: &str, deadline_ms: u64)
        -> Result<Option<Vec<u8>>, BusError>;

    fn queue_receive_tagged(
        &mut self,
        queue: &str,
        deadline_ms: u64,
    ) -> Result<Option<TaggedMessage>, BusError> {
        Ok(self
            .queue_receive(queue, deadline_ms)?
            .map(|p| (Origin::Local, p)))
    }

    /// Non-blocking pop (`tryOnce = true` on the wire). Never calls
    /// `queue_receive(queue, 0)` (which requests an infinite wait on the broker).
    fn queue_try_receive(&mut self, queue: &str) -> Result<Option<Vec<u8>>, BusError>;

    fn queue_try_receive_tagged(&mut self, queue: &str) -> Result<Option<TaggedMessage>, BusError> {
        Ok(self.queue_try_receive(queue)?.map(|p| (Origin::Local, p)))
    }
}

/// Named set membership operations.
pub trait SetBus {
    fn set_add(&mut self, set: &str, member: &str) -> Result<bool, BusError>;
    fn set_remove(&mut self, set: &str, member: &str) -> Result<bool, BusError>;
    fn set_has(&mut self, set: &str, member: &str) -> Result<bool, BusError>;
    fn set_all(&mut self, set: &str) -> Result<Vec<String>, BusError>;

    /// Uncached broker `set_all` for callers requiring strict linearizability
    /// with concurrent updates. Defaults to [`SetBus::set_all`] for direct
    /// clients and test doubles; overridden on [`MirroredClient`].
    fn set_all_fresh(&mut self, set: &str) -> Result<Vec<String>, BusError> {
        self.set_all(set)
    }
}

/// Bounded append-only topic log publish/subscribe.
pub trait TopicBus {
    fn topic_publish(&mut self, topic: &str, payload: &[u8], max_len: u32)
        -> Result<u64, BusError>;

    fn topic_subscribe(&mut self, topic: &str, from_seq: u64) -> Result<(), BusError> {
        let _ = (topic, from_seq);
        Ok(())
    }

    fn next_notification(&mut self) -> Result<Notification, BusError> {
        Err(BusError::Idle)
    }
}

/// Atomic change-detecting fault raise and clear.
pub trait FaultBus {
    fn fault_raise(&mut self, group: &str, code: &str) -> Result<bool, BusError>;
    fn fault_clear(&mut self, group: &str, code: &str) -> Result<bool, BusError>;
}

/// Broker-routed RPC client and handler operations.
pub trait RpcBus {
    fn rpc_call(
        &mut self,
        method: &str,
        payload: &[u8],
        deadline_ms: u64,
    ) -> Result<Vec<u8>, BusError>;

    fn rpc_register(&mut self, method: &str) -> Result<(), BusError> {
        let _ = method;
        Ok(())
    }

    fn next_invoke(&mut self) -> Result<Invoke, BusError> {
        Err(BusError::Idle)
    }

    fn try_next_invoke(&mut self) -> Result<Option<Invoke>, BusError> {
        Ok(None)
    }

    fn rpc_reply(&mut self, call_id: u64, payload: &[u8], error: &str) -> Result<(), BusError> {
        let _ = (call_id, payload, error);
        Ok(())
    }
}

/// Atomic server-side multi-op transaction batch.
pub trait TransactionBus {
    fn transaction(&mut self, ops: &[Op]) -> Result<(), BusError>;
}

/// Broker settings-barrier readiness probe.
pub trait StatusBus {
    fn status(&mut self) -> Result<BrokerStatus, BusError>;
}

/// Dirty-tracking metadata exposed by push-mirrored clients. Direct clients
/// and test doubles return `None` / `0` so callers fall back to scanning all
/// watched keys/queues.
pub trait MirrorMeta {
    fn take_dirty_states(&mut self) -> Option<BTreeSet<StateKey>> {
        None
    }

    fn take_dirty_sets(&mut self) -> Option<BTreeSet<String>> {
        None
    }

    fn take_dirty_queues(&mut self) -> Option<BTreeSet<String>> {
        None
    }

    fn mirror_generation(&self) -> u64 {
        0
    }
}

// ------------------------------------------------------------------ Client --

impl StateBus for Client {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError> {
        Client::state_get(self, key)
    }

    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, BusError> {
        Client::state_push(self, key, fields)
    }

    fn state_expire(&mut self, key: StateKey, ttl_ms: u64) -> Result<(), BusError> {
        Client::state_expire(self, key, ttl_ms)
    }
}

impl QueueBus for Client {
    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError> {
        Client::queue_send(self, queue, payload)
    }

    fn queue_send_tagged(
        &mut self,
        queue: &str,
        origin: Origin,
        payload: &[u8],
    ) -> Result<(), BusError> {
        Client::queue_send_tagged(self, queue, origin, payload)
    }

    fn queue_receive(
        &mut self,
        queue: &str,
        deadline_ms: u64,
    ) -> Result<Option<Vec<u8>>, BusError> {
        Client::queue_receive(self, queue, deadline_ms)
    }

    fn queue_receive_tagged(
        &mut self,
        queue: &str,
        deadline_ms: u64,
    ) -> Result<Option<TaggedMessage>, BusError> {
        Client::queue_receive_tagged(self, queue, deadline_ms)
    }

    fn queue_try_receive(&mut self, queue: &str) -> Result<Option<Vec<u8>>, BusError> {
        Client::queue_try_receive(self, queue)
    }

    fn queue_try_receive_tagged(&mut self, queue: &str) -> Result<Option<TaggedMessage>, BusError> {
        Client::queue_try_receive_tagged(self, queue)
    }
}

impl SetBus for Client {
    fn set_add(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
        Client::set_add(self, set, member)
    }

    fn set_remove(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
        Client::set_remove(self, set, member)
    }

    fn set_has(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
        Client::set_has(self, set, member)
    }

    fn set_all(&mut self, set: &str) -> Result<Vec<String>, BusError> {
        Client::set_all(self, set)
    }
}

impl TopicBus for Client {
    fn topic_publish(
        &mut self,
        topic: &str,
        payload: &[u8],
        max_len: u32,
    ) -> Result<u64, BusError> {
        Client::topic_publish(self, topic, payload, max_len)
    }

    fn topic_subscribe(&mut self, topic: &str, from_seq: u64) -> Result<(), BusError> {
        Client::topic_subscribe(self, topic, from_seq)
    }

    fn next_notification(&mut self) -> Result<Notification, BusError> {
        Client::next_notification(self)
    }
}

impl FaultBus for Client {
    fn fault_raise(&mut self, group: &str, code: &str) -> Result<bool, BusError> {
        Client::fault_raise(self, group, code)
    }

    fn fault_clear(&mut self, group: &str, code: &str) -> Result<bool, BusError> {
        Client::fault_clear(self, group, code)
    }
}

impl RpcBus for Client {
    fn rpc_call(
        &mut self,
        method: &str,
        payload: &[u8],
        deadline_ms: u64,
    ) -> Result<Vec<u8>, BusError> {
        Client::rpc_call(self, method, payload, deadline_ms)
    }

    fn rpc_register(&mut self, method: &str) -> Result<(), BusError> {
        Client::rpc_register(self, method)
    }

    fn next_invoke(&mut self) -> Result<Invoke, BusError> {
        Client::next_invoke(self)
    }

    fn try_next_invoke(&mut self) -> Result<Option<Invoke>, BusError> {
        Client::try_next_invoke(self)
    }

    fn rpc_reply(&mut self, call_id: u64, payload: &[u8], error: &str) -> Result<(), BusError> {
        Client::rpc_reply(self, call_id, payload, error)
    }
}

impl TransactionBus for Client {
    fn transaction(&mut self, ops: &[Op]) -> Result<(), BusError> {
        Client::transaction(self, ops)
    }
}

impl StatusBus for Client {
    fn status(&mut self) -> Result<BrokerStatus, BusError> {
        Client::status(self)
    }
}

impl MirrorMeta for Client {}

// ---------------------------------------------------------- MirroredClient --

impl StateBus for MirroredClient {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError> {
        MirroredClient::state_get(self, key)
    }

    fn state_get_fresh(&mut self, key: StateKey) -> Result<Hash, BusError> {
        MirroredClient::state_get_fresh(self, key)
    }

    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, BusError> {
        MirroredClient::state_push(self, key, fields)
    }

    fn state_expire(&mut self, key: StateKey, ttl_ms: u64) -> Result<(), BusError> {
        MirroredClient::state_expire(self, key, ttl_ms)
    }

    fn get_field(&mut self, key: StateKey, field: &str) -> Result<Option<String>, BusError> {
        MirroredClient::get_field(self, key, field)
    }
}

impl QueueBus for MirroredClient {
    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError> {
        MirroredClient::queue_send(self, queue, payload)
    }

    fn queue_send_tagged(
        &mut self,
        queue: &str,
        origin: Origin,
        payload: &[u8],
    ) -> Result<(), BusError> {
        MirroredClient::queue_send_tagged(self, queue, origin, payload)
    }

    fn queue_receive(
        &mut self,
        queue: &str,
        deadline_ms: u64,
    ) -> Result<Option<Vec<u8>>, BusError> {
        MirroredClient::queue_receive(self, queue, deadline_ms)
    }

    fn queue_receive_tagged(
        &mut self,
        queue: &str,
        deadline_ms: u64,
    ) -> Result<Option<TaggedMessage>, BusError> {
        MirroredClient::queue_receive_tagged(self, queue, deadline_ms)
    }

    fn queue_try_receive(&mut self, queue: &str) -> Result<Option<Vec<u8>>, BusError> {
        MirroredClient::queue_try_receive(self, queue)
    }

    fn queue_try_receive_tagged(&mut self, queue: &str) -> Result<Option<TaggedMessage>, BusError> {
        MirroredClient::queue_try_receive_tagged(self, queue)
    }
}

impl SetBus for MirroredClient {
    fn set_add(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
        MirroredClient::set_add(self, set, member)
    }

    fn set_remove(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
        MirroredClient::set_remove(self, set, member)
    }

    fn set_has(&mut self, set: &str, member: &str) -> Result<bool, BusError> {
        MirroredClient::set_has(self, set, member)
    }

    fn set_all(&mut self, set: &str) -> Result<Vec<String>, BusError> {
        MirroredClient::set_all(self, set)
    }

    fn set_all_fresh(&mut self, set: &str) -> Result<Vec<String>, BusError> {
        MirroredClient::set_all_fresh(self, set)
    }
}

impl TopicBus for MirroredClient {
    fn topic_publish(
        &mut self,
        topic: &str,
        payload: &[u8],
        max_len: u32,
    ) -> Result<u64, BusError> {
        MirroredClient::topic_publish(self, topic, payload, max_len)
    }

    fn topic_subscribe(&mut self, topic: &str, from_seq: u64) -> Result<(), BusError> {
        MirroredClient::topic_subscribe(self, topic, from_seq)
    }

    fn next_notification(&mut self) -> Result<Notification, BusError> {
        MirroredClient::next_notification(self)
    }
}

impl FaultBus for MirroredClient {
    fn fault_raise(&mut self, group: &str, code: &str) -> Result<bool, BusError> {
        MirroredClient::fault_raise(self, group, code)
    }

    fn fault_clear(&mut self, group: &str, code: &str) -> Result<bool, BusError> {
        MirroredClient::fault_clear(self, group, code)
    }
}

impl RpcBus for MirroredClient {
    fn rpc_call(
        &mut self,
        method: &str,
        payload: &[u8],
        deadline_ms: u64,
    ) -> Result<Vec<u8>, BusError> {
        MirroredClient::rpc_call(self, method, payload, deadline_ms)
    }

    fn rpc_register(&mut self, method: &str) -> Result<(), BusError> {
        MirroredClient::rpc_register(self, method)
    }

    fn next_invoke(&mut self) -> Result<Invoke, BusError> {
        MirroredClient::next_invoke(self)
    }

    fn try_next_invoke(&mut self) -> Result<Option<Invoke>, BusError> {
        MirroredClient::try_next_invoke(self)
    }

    fn rpc_reply(&mut self, call_id: u64, payload: &[u8], error: &str) -> Result<(), BusError> {
        MirroredClient::rpc_reply(self, call_id, payload, error)
    }
}

impl TransactionBus for MirroredClient {
    fn transaction(&mut self, ops: &[Op]) -> Result<(), BusError> {
        MirroredClient::transaction(self, ops)
    }
}

impl StatusBus for MirroredClient {
    fn status(&mut self) -> Result<BrokerStatus, BusError> {
        MirroredClient::status(self)
    }
}

impl MirrorMeta for MirroredClient {
    fn take_dirty_states(&mut self) -> Option<BTreeSet<StateKey>> {
        (self.mirror().is_connected() && self.mirror().watches_any_state())
            .then(|| self.mirror().take_dirty_states())
    }

    fn take_dirty_sets(&mut self) -> Option<BTreeSet<String>> {
        (self.mirror().is_connected() && self.mirror().watches_any_set())
            .then(|| self.mirror().take_dirty_sets())
    }

    fn take_dirty_queues(&mut self) -> Option<BTreeSet<String>> {
        (self.mirror().is_connected() && self.mirror().watches_any_queue())
            .then(|| self.mirror().take_dirty_queues())
    }

    fn mirror_generation(&self) -> u64 {
        self.mirror().generation()
    }
}
