//! The narrow slice of the bus the service uses. Two implementations exist —
//! the shipped `scootie-bus` client (the real broker) and the recording
//! `FakeBus` double in `tests/unit.rs` (which drives the settle/RPC timing
//! tests) — so a trait is warranted; it is not abstraction for its own sake.

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::{Client, Inbound};
use scootie_bus::state_keys_capnp::StateKey;

pub trait Bus {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, String>;
    fn state_push(&mut self, key: StateKey, fields: &[(String, Val)]) -> Result<Vec<String>, String>;
    fn topic_publish(&mut self, topic: &str, payload: &[u8], max_len: u32) -> Result<u64, String>;
    fn rpc_register(&mut self, method: &str) -> Result<(), String>;
    /// Blocking read of the next routed `rpcInvoke`: `(call_id, method, payload)`.
    fn next_invoke(&mut self) -> Result<(u64, String, Vec<u8>), String>;
    fn rpc_reply(&mut self, call_id: u64, payload: &[u8], error: &str) -> Result<(), String>;
}

impl Bus for Client {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, String> {
        Client::state_get(self, key)
    }
    fn state_push(&mut self, key: StateKey, fields: &[(String, Val)]) -> Result<Vec<String>, String> {
        Client::state_push(self, key, fields)
    }
    fn topic_publish(&mut self, topic: &str, payload: &[u8], max_len: u32) -> Result<u64, String> {
        Client::topic_publish(self, topic, payload, max_len)
    }
    fn rpc_register(&mut self, method: &str) -> Result<(), String> {
        Client::rpc_register(self, method)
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
        Client::rpc_reply(self, call_id, payload, error)
    }
}

