//! The narrow slice of the bus the service uses. Three implementations exist —
//! [`scootie_bus::MirroredClient`] (the production adapter opened via
//! [`connect_mirrored`], backed by a push-updated [`scootie_bus::StateMirror`]
//! for zero-poll reads), bare [`scootie_bus::client::Client`] (harness and
//! integration tests), and a recording double in unit tests.

use std::path::Path;

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::{Client, Op};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{BusError, DisconnectPolicy, MirroredClient, StateMirror};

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

macro_rules! impl_bus {
    ($ty:ty) => {
        impl Bus for $ty {
            fn state_get(&mut self, key: StateKey) -> Result<Hash, String> {
                Ok(<$ty>::state_get(self, key)?)
            }
            fn state_push(
                &mut self,
                key: StateKey,
                fields: &[(String, Val)],
            ) -> Result<Vec<String>, String> {
                Ok(<$ty>::state_push(self, key, fields)?)
            }
            fn queue_receive(
                &mut self,
                queue: &str,
                deadline_ms: u64,
            ) -> Result<Option<Vec<u8>>, String> {
                Ok(<$ty>::queue_receive(self, queue, deadline_ms)?)
            }
            fn fault_raise(&mut self, group: &str, code: &str, desc: &str) -> Result<bool, String> {
                Ok(<$ty>::fault_raise(self, group, code, desc)?)
            }
            fn fault_clear(&mut self, group: &str, code: &str) -> Result<bool, String> {
                Ok(<$ty>::fault_clear(self, group, code)?)
            }
            fn topic_publish(
                &mut self,
                topic: &str,
                payload: &[u8],
                max_len: u32,
            ) -> Result<u64, String> {
                Ok(<$ty>::topic_publish(self, topic, payload, max_len)?)
            }
            fn set_all(&mut self, set: &str) -> Result<Vec<String>, String> {
                Ok(<$ty>::set_all(self, set)?)
            }
            fn transaction(&mut self, ops: &[Op]) -> Result<(), String> {
                Ok(<$ty>::transaction(self, ops)?)
            }
        }
    };
}

impl_bus!(Client);
impl_bus!(MirroredClient);

/// Connect a [`MirroredClient`] to the broker at `socket`, mirroring all state
/// keys (`System`, `Settings`) and sets (`keycard:authorized`,
/// `keycard:masters`, `keycard:phones`, `power:inhibits`) read by the keycard
/// service.
pub fn connect_mirrored(socket: impl AsRef<Path>) -> Result<MirroredClient, BusError> {
    let spec = StateMirror::builder()
        .state_all(StateKey::System)
        .state_all(StateKey::Settings)
        .set(SET_AUTHORIZED)
        .set(SET_MASTERS)
        .set(SET_PHONES)
        .set(SET_POWER_INHIBITS)
        .build();
    MirroredClient::builder(spec)
        .disconnect_policy(DisconnectPolicy::FallbackToClient)
        .connect(socket)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    use scootie_bus::broker::{self, Broker};
    use scootie_bus::settings::Schema;

    #[test]
    fn mirrored_client_serves_state_and_sets_in_memory() {
        let dir = std::env::temp_dir().join(format!(
            "scootie-keycard-mirrored-{}-{}",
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

        let mut live = connect_mirrored(&sock).unwrap();
        assert!(live.is_mirror_connected());

        let sys = Bus::state_get(&mut live, StateKey::System).unwrap();
        assert_eq!(
            sys.get("settings-store-health"),
            Some(&Val::Text("healthy".into()))
        );
        assert_eq!(
            Bus::set_all(&mut live, SET_AUTHORIZED).unwrap(),
            vec!["AABBCCDD".to_string()]
        );
        assert_eq!(
            Bus::set_all(&mut live, SET_POWER_INHIBITS).unwrap(),
            vec!["scootie-modem".to_string()]
        );

        let mirror_gen = live.generation();
        writer.set_add(SET_MASTERS, "11223344").unwrap();
        assert!(live.wait_change(mirror_gen, Duration::from_secs(2)) > mirror_gen);
        assert_eq!(
            Bus::set_all(&mut live, SET_MASTERS).unwrap(),
            vec!["11223344".to_string()]
        );

        drop(live);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
