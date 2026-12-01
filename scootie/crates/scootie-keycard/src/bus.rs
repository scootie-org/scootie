//! The narrow slice of the bus the service uses. Two implementations exist —
//! the shipped `scootie-bus` client (the real broker) and, in this crate's tests,
//! a recording double — so a trait is warranted; it is not abstraction for its
//! own sake.

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::Op;
use scootie_bus::state_keys_capnp::StateKey;

pub trait Bus {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, String>;
    fn state_push(&mut self, key: StateKey, fields: &[(String, Val)]) -> Result<Vec<String>, String>;
    /// Blocking receive with a deadline: `0` blocks forever; a positive value
    /// bounds the wait in milliseconds.
    fn queue_receive(&mut self, queue: &str, deadline_ms: u64) -> Result<Option<Vec<u8>>, String>;
    fn fault_raise(&mut self, group: &str, code: &str, desc: &str) -> Result<bool, String>;
    fn fault_clear(&mut self, group: &str, code: &str) -> Result<bool, String>;
    /// Append to a retained topic (the dashboard event stream).
    fn topic_publish(&mut self, topic: &str, payload: &[u8], max_len: u32) -> Result<u64, String>;
    /// Current members of a set, so a snapshot can compute its diff.
    fn set_all(&mut self, set: &str) -> Result<Vec<String>, String>;
    /// Apply set operations atomically.
    fn transaction(&mut self, ops: &[Op]) -> Result<(), String>;
}

impl Bus for scootie_bus::client::Client {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, String> {
        scootie_bus::client::Client::state_get(self, key)
    }
    fn state_push(&mut self, key: StateKey, fields: &[(String, Val)]) -> Result<Vec<String>, String> {
        scootie_bus::client::Client::state_push(self, key, fields)
    }
    fn queue_receive(&mut self, queue: &str, deadline_ms: u64) -> Result<Option<Vec<u8>>, String> {
        scootie_bus::client::Client::queue_receive(self, queue, deadline_ms)
    }
    fn fault_raise(&mut self, group: &str, code: &str, desc: &str) -> Result<bool, String> {
        scootie_bus::client::Client::fault_raise(self, group, code, desc)
    }
    fn fault_clear(&mut self, group: &str, code: &str) -> Result<bool, String> {
        scootie_bus::client::Client::fault_clear(self, group, code)
    }
    fn topic_publish(&mut self, topic: &str, payload: &[u8], max_len: u32) -> Result<u64, String> {
        scootie_bus::client::Client::topic_publish(self, topic, payload, max_len)
    }
    fn set_all(&mut self, set: &str) -> Result<Vec<String>, String> {
        scootie_bus::client::Client::set_all(self, set)
    }
    fn transaction(&mut self, ops: &[Op]) -> Result<(), String> {
        scootie_bus::client::Client::transaction(self, ops)
    }
}

