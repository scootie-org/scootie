//! The narrow slice of the bus the service uses. Production runs through
//! [`LiveBus`] (backed by a push-based [`scootie_bus::StateMirror`] for
//! `Alarm` and `PowerManager`), tests and the scenario harness pass [`Client`]
//! or a recording `FakeBus` double directly.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::{Client, Inbound};
use scootie_bus::mirror::WakeCallback;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{BusError, StateMirror};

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
pub struct LiveBus {
    client: Client,
    mirror: StateMirror,
    mirror_stop: Arc<AtomicBool>,
}

impl LiveBus {
    /// Connect to the broker at `socket`, start the push-based [`StateMirror`]
    /// for [`WATCHED_STATE_KEYS`], and wait briefly for the initial seed.
    pub fn connect(socket: impl AsRef<Path>) -> Result<Self, BusError> {
        Self::connect_inner(socket.as_ref(), None)
    }

    /// Like [`LiveBus::connect`], attaching a wake callback invoked whenever
    /// mirrored state changes.
    pub fn connect_with_wake(
        socket: impl AsRef<Path>,
        wake: WakeCallback,
    ) -> Result<Self, BusError> {
        Self::connect_inner(socket.as_ref(), Some(wake))
    }

    fn connect_inner(socket: &Path, wake: Option<WakeCallback>) -> Result<Self, BusError> {
        let client = Client::connect(socket).map_err(BusError::from_io)?;
        let mirror_stop = Arc::new(AtomicBool::new(false));
        let mut builder = StateMirror::builder();
        for &key in WATCHED_STATE_KEYS {
            builder = builder.state_all(key);
        }
        if let Some(cb) = wake {
            builder = builder.wake_arc(cb);
        }
        let mirror = builder.start(socket, Arc::clone(&mirror_stop));
        wait_for_seed(&mirror, Duration::from_secs(2));
        Ok(Self {
            client,
            mirror,
            mirror_stop,
        })
    }

    pub fn mirror(&self) -> &StateMirror {
        &self.mirror
    }

    pub fn generation(&self) -> u64 {
        self.mirror.generation()
    }

    pub fn wait_change(&self, since_gen: u64, timeout: Duration) -> u64 {
        self.mirror.wait_change(since_gen, timeout)
    }

    pub fn forget_rpc_registration(&mut self, method: &str) {
        self.client.forget_rpc_registration(method);
    }

    pub fn stop(&self) {
        self.mirror_stop.store(true, Ordering::SeqCst);
        self.mirror.stop();
    }
}

impl Bus for LiveBus {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, String> {
        if WATCHED_STATE_KEYS.contains(&key) {
            if !self.mirror.is_connected() {
                return Err(
                    BusError::Disconnected("state mirror not connected".to_string()).into(),
                );
            }
            let hash = self
                .mirror
                .get_state(key)
                .into_iter()
                .map(|(k, v)| (k, Val::Text(v)))
                .collect();
            return Ok(hash);
        }
        self.client.state_get(key).map_err(Into::into)
    }

    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, String> {
        self.client.state_push(key, fields).map_err(Into::into)
    }

    fn topic_publish(&mut self, topic: &str, payload: &[u8], max_len: u32) -> Result<u64, String> {
        self.client
            .topic_publish(topic, payload, max_len)
            .map_err(Into::into)
    }

    fn rpc_register(&mut self, method: &str) -> Result<(), String> {
        self.client.rpc_register(method).map_err(Into::into)
    }

    fn next_invoke(&mut self) -> Result<(u64, String, Vec<u8>), String> {
        Bus::next_invoke(&mut self.client)
    }

    fn rpc_reply(&mut self, call_id: u64, payload: &[u8], error: &str) -> Result<(), String> {
        self.client
            .rpc_reply(call_id, payload, error)
            .map_err(Into::into)
    }
}

fn wait_for_seed(mirror: &StateMirror, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let gen = mirror.generation();
        if mirror.is_connected() {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        mirror.wait_change(gen, remaining.min(Duration::from_millis(50)));
    }
}
