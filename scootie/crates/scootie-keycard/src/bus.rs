//! The narrow slice of the bus the service uses, composed from `scootie-bus`
//! capability traits. Automatically covers [`scootie_bus::MirroredClient`]
//! (production, via [`mirrored_builder`] / [`connect_mirrored`]), bare
//! [`scootie_bus::client::Client`] (harness and integration tests), and test
//! doubles.

use std::path::Path;

use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{
    BusError, DisconnectPolicy, FaultBus, MirrorMeta, MirroredClient, MirroredClientBuilder,
    QueueBus, SetBus, StateBus, StateMirror, TopicBus, TransactionBus,
};

use crate::service::{COMMAND_QUEUE, SET_AUTHORIZED, SET_MASTERS, SET_PHONES};

/// Power-inhibitor set watched alongside the keycard credential sets.
pub const SET_POWER_INHIBITS: &str = "power:inhibits";

/// Local-only ring LED queue owned by `scootie-vehicle` (LP5562 on i²c-2).
pub const Q_LED_RING: &str = "scooter:led:ring";

/// Turn-signal PWM fade queue owned by `scootie-vehicle`.
pub const Q_LED_FADE: &str = "scooter:led:fade";

pub trait Bus:
    StateBus + QueueBus + SetBus + TopicBus + FaultBus + TransactionBus + MirrorMeta
{
}

impl<T> Bus for T where
    T: StateBus + QueueBus + SetBus + TopicBus + FaultBus + TransactionBus + MirrorMeta
{
}

/// Build a [`MirroredClientBuilder`] mirroring all state keys (`System`,
/// `Settings`), sets (`keycard:authorized`, `keycard:masters`,
/// `keycard:phones`, `power:inhibits`), and the `scooter:keycard` command
/// queue.
pub fn mirrored_builder() -> MirroredClientBuilder {
    let spec = StateMirror::builder()
        .state_all(StateKey::System)
        .state_all(StateKey::Settings)
        .set(SET_AUTHORIZED)
        .set(SET_MASTERS)
        .set(SET_PHONES)
        .set(SET_POWER_INHIBITS)
        .queue(COMMAND_QUEUE)
        .build();
    MirroredClient::builder(spec).disconnect_policy(DisconnectPolicy::FallbackToClient)
}

/// Connect a [`MirroredClient`] to the broker at `socket`, mirroring all state
/// keys, sets, and command queue read by the keycard service.
pub fn connect_mirrored(socket: impl AsRef<Path>) -> Result<MirroredClient, BusError> {
    mirrored_builder().connect(socket)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    use scootie_bus::broker::{self, Broker, Val};
    use scootie_bus::client::Client;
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

        let sys = StateBus::state_get(&mut live, StateKey::System).unwrap();
        assert_eq!(
            sys.get("settings-store-health"),
            Some(&Val::Text("healthy".into()))
        );
        assert_eq!(
            SetBus::set_all(&mut live, SET_AUTHORIZED).unwrap(),
            vec!["AABBCCDD".to_string()]
        );
        assert_eq!(
            SetBus::set_all(&mut live, SET_POWER_INHIBITS).unwrap(),
            vec!["scootie-modem".to_string()]
        );

        let mirror_gen = live.generation();
        writer.set_add(SET_MASTERS, "11223344").unwrap();
        assert!(live.wait_change(mirror_gen, Duration::from_secs(2)) > mirror_gen);
        assert_eq!(
            SetBus::set_all(&mut live, SET_MASTERS).unwrap(),
            vec!["11223344".to_string()]
        );

        // Queue readiness notifications arrive via the mirror too.
        let mirror_gen = live.generation();
        writer.queue_send(COMMAND_QUEUE, b"count").unwrap();
        assert!(live.wait_change(mirror_gen, Duration::from_secs(2)) > mirror_gen);
        let dirty = live.take_dirty_queues();
        assert!(dirty.contains(COMMAND_QUEUE));

        drop(live);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
