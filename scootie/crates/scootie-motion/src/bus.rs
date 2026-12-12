//! The narrow slice of the bus the service uses. Production runs through
//! [`LiveBus`] (a [`scootie_bus::MirroredClient`] mirroring `Alarm` and
//! `PowerManager`), tests and the scenario harness pass [`Client`]
//! or a recording `FakeBus` double directly.

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::{Client, Inbound};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{DisconnectPolicy, MirroredClient, MirroredClientBuilder, StateMirror};

/// State keys read by `scootie-motion` and kept hot in memory by [`LiveBus`].
pub const WATCHED_STATE_KEYS: &[StateKey] = &[StateKey::Alarm, StateKey::PowerManager];

pub trait Bus {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, String>;
    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, String>;
    fn topic_publish(&mut self, topic: &str, payload: &[u8], max_len: u32) -> Result<u64, String>;
    fn rpc_register(&mut self, method: &str) -> Result<(), String>;
    /// Blocking read of the next routed `rpcInvoke`: `(call_id, method, payload)`.
    fn next_invoke(&mut self) -> Result<(u64, String, Vec<u8>), String>;
    fn rpc_reply(&mut self, call_id: u64, payload: &[u8], error: &str) -> Result<(), String>;
}

impl Bus for Client {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, String> {
        Client::state_get(self, key).map_err(Into::into)
    }
    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, String> {
        Client::state_push(self, key, fields).map_err(Into::into)
    }
    fn topic_publish(&mut self, topic: &str, payload: &[u8], max_len: u32) -> Result<u64, String> {
        Client::topic_publish(self, topic, payload, max_len).map_err(Into::into)
    }
    fn rpc_register(&mut self, method: &str) -> Result<(), String> {
        Client::rpc_register(self, method).map_err(Into::into)
    }
    fn next_invoke(&mut self) -> Result<(u64, String, Vec<u8>), String> {
        loop {
            match Client::read(self)? {
                Inbound::Invoke(i) => return Ok((i.call_id, i.method, i.payload)),
                Inbound::Notification(_) => continue,
                Inbound::Response(_) => {
                    return Err("unexpected response while awaiting an rpcInvoke".to_string())
                }
            }
        }
    }
    fn rpc_reply(&mut self, call_id: u64, payload: &[u8], error: &str) -> Result<(), String> {
        Client::rpc_reply(self, call_id, payload, error).map_err(Into::into)
    }
}

/// Production bus adapter for `scootie-motion`: writes, topic publishes and RPC
/// replies go through a [`Client`], while watched state keys (`Alarm`,
/// `PowerManager`) are served in memory from a push-based [`StateMirror`].
pub type LiveBus = MirroredClient;

/// Configure a [`MirroredClientBuilder`] for `scootie-motion` watching
/// [`WATCHED_STATE_KEYS`] with fail-closed reads.
pub fn live_bus_builder() -> MirroredClientBuilder {
    let mut builder = StateMirror::builder();
    for &key in WATCHED_STATE_KEYS {
        builder = builder.state_all(key);
    }
    MirroredClient::builder(builder.build()).disconnect_policy(DisconnectPolicy::FailClosed)
}

impl Bus for MirroredClient {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, String> {
        MirroredClient::state_get(self, key).map_err(Into::into)
    }

    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, String> {
        MirroredClient::state_push(self, key, fields).map_err(Into::into)
    }

    fn topic_publish(&mut self, topic: &str, payload: &[u8], max_len: u32) -> Result<u64, String> {
        MirroredClient::topic_publish(self, topic, payload, max_len).map_err(Into::into)
    }

    fn rpc_register(&mut self, method: &str) -> Result<(), String> {
        MirroredClient::rpc_register(self, method).map_err(Into::into)
    }

    fn next_invoke(&mut self) -> Result<(u64, String, Vec<u8>), String> {
        Bus::next_invoke(self.client_mut())
    }

    fn rpc_reply(&mut self, call_id: u64, payload: &[u8], error: &str) -> Result<(), String> {
        MirroredClient::rpc_reply(self, call_id, payload, error).map_err(Into::into)
    }
}
