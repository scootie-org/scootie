//! The narrow slice of the bus the service uses. Three implementations exist —
//! [`LiveBus`] (the production adapter backed by a push-updated
//! [`scootie_bus::StateMirror`] for zero-poll reads), bare
//! [`scootie_bus::client::Client`] (harness/integration tests), and a recording
//! double in unit tests.

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::{Client, Op};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::StateMirror;

use crate::service::{SET_AUTHORIZED, SET_MASTERS, SET_PHONES};

/// Power-inhibitor set watched alongside the keycard credential sets.
pub const SET_POWER_INHIBITS: &str = "power:inhibits";

pub trait Bus {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, String>;
    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, String>;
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

impl Bus for Client {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, String> {
        Ok(Client::state_get(self, key)?)
    }
    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, String> {
        Ok(Client::state_push(self, key, fields)?)
    }
    fn queue_receive(&mut self, queue: &str, deadline_ms: u64) -> Result<Option<Vec<u8>>, String> {
        Ok(Client::queue_receive(self, queue, deadline_ms)?)
    }
    fn fault_raise(&mut self, group: &str, code: &str, desc: &str) -> Result<bool, String> {
        Ok(Client::fault_raise(self, group, code, desc)?)
    }
    fn fault_clear(&mut self, group: &str, code: &str) -> Result<bool, String> {
        Ok(Client::fault_clear(self, group, code)?)
    }
    fn topic_publish(&mut self, topic: &str, payload: &[u8], max_len: u32) -> Result<u64, String> {
        Ok(Client::topic_publish(self, topic, payload, max_len)?)
    }
    fn set_all(&mut self, set: &str) -> Result<Vec<String>, String> {
        Ok(Client::set_all(self, set)?)
    }
    fn transaction(&mut self, ops: &[Op]) -> Result<(), String> {
        Ok(Client::transaction(self, ops)?)
    }
}

/// Production bus adapter backed by a push-updated [`StateMirror`] for all
/// watched state keys (`System`, `Settings`) and sets (`keycard:authorized`,
/// `keycard:masters`, `keycard:phones`, `power:inhibits`), eliminating periodic
/// `state_get` and `set_all` broker polling.
pub struct LiveBus {
    client: Client,
    mirror: StateMirror,
}

impl LiveBus {
    /// Connect to the broker at `socket` and start mirroring all watched state
    /// keys and sets.
    pub fn connect(socket: impl AsRef<Path>, stop: Arc<AtomicBool>) -> std::io::Result<Self> {
        let path = socket.as_ref();
        let client = Client::connect(path)?;
        let mirror = StateMirror::builder()
            .state_all(StateKey::System)
            .state_all(StateKey::Settings)
            .set(SET_AUTHORIZED)
            .set(SET_MASTERS)
            .set(SET_PHONES)
            .set(SET_POWER_INHIBITS)
            .start(path.to_path_buf(), stop);
        mirror.wait_change(0, Duration::from_secs(2));
        Ok(Self { client, mirror })
    }

    /// Borrow the underlying push-based state mirror.
    pub fn mirror(&self) -> &StateMirror {
        &self.mirror
    }

    fn is_mirrored_state(key: StateKey) -> bool {
        matches!(key, StateKey::System | StateKey::Settings)
    }

    fn is_mirrored_set(set: &str) -> bool {
        matches!(
            set,
            SET_AUTHORIZED | SET_MASTERS | SET_PHONES | SET_POWER_INHIBITS
        )
    }
}

impl Bus for LiveBus {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, String> {
        if Self::is_mirrored_state(key) && self.mirror.is_connected() {
            let fields = self
                .mirror
                .get_state(key)
                .into_iter()
                .map(|(k, v)| (k, Val::Text(v)))
                .collect();
            return Ok(fields);
        }
        Ok(self.client.state_get(key)?)
    }

    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, String> {
        Ok(self.client.state_push(key, fields)?)
    }

    fn queue_receive(&mut self, queue: &str, deadline_ms: u64) -> Result<Option<Vec<u8>>, String> {
        Ok(self.client.queue_receive(queue, deadline_ms)?)
    }

    fn fault_raise(&mut self, group: &str, code: &str, desc: &str) -> Result<bool, String> {
        Ok(self.client.fault_raise(group, code, desc)?)
    }

    fn fault_clear(&mut self, group: &str, code: &str) -> Result<bool, String> {
        Ok(self.client.fault_clear(group, code)?)
    }

    fn topic_publish(&mut self, topic: &str, payload: &[u8], max_len: u32) -> Result<u64, String> {
        Ok(self.client.topic_publish(topic, payload, max_len)?)
    }

    fn set_all(&mut self, set: &str) -> Result<Vec<String>, String> {
        if Self::is_mirrored_set(set) && self.mirror.is_connected() {
            return Ok(self.mirror.get_set(set).into_iter().collect());
        }
        Ok(self.client.set_all(set)?)
    }

    fn transaction(&mut self, ops: &[Op]) -> Result<(), String> {
        Ok(self.client.transaction(ops)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scootie_bus::broker::{self, Broker};
    use scootie_bus::settings::Schema;

    #[test]
    fn live_bus_serves_mirrored_state_and_sets_in_memory() {
        let dir = std::env::temp_dir().join(format!(
            "scootie-keycard-livebus-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("bus.sock");
        let broker = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
        broker.seed_settings().unwrap();
        let listener = broker::bind(&sock).unwrap();
        std::thread::spawn(move || {
            let _ = broker::serve(broker, listener);
        });

        let mut writer = Client::connect(&sock).unwrap();
        writer.set_add(SET_AUTHORIZED, "AABBCCDD").unwrap();
        writer.set_add(SET_POWER_INHIBITS, "scootie-modem").unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let mut live = LiveBus::connect(&sock, Arc::clone(&stop)).unwrap();
        assert!(live.mirror().is_connected());

        let sys = live.state_get(StateKey::System).unwrap();
        assert_eq!(
            sys.get("settings-store-health"),
            Some(&Val::Text("healthy".into()))
        );
        assert_eq!(
            live.set_all(SET_AUTHORIZED).unwrap(),
            vec!["AABBCCDD".to_string()]
        );
        assert_eq!(
            live.set_all(SET_POWER_INHIBITS).unwrap(),
            vec!["scootie-modem".to_string()]
        );

        let mirror_gen = live.mirror().generation();
        writer.set_add(SET_MASTERS, "11223344").unwrap();
        assert!(
            live.mirror()
                .wait_change(mirror_gen, Duration::from_secs(2))
                > mirror_gen
        );
        assert_eq!(
            live.set_all(SET_MASTERS).unwrap(),
            vec!["11223344".to_string()]
        );

        drop(live);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
