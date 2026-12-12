//! The narrow slice of the bus the service uses, plus the state-key handles it
//! reads and writes and the push-mirror specification for the shipped binary.

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::Client;
use scootie_bus::mirror::MirrorSpec;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{BusError, MirroredClient, StateMirror};

/// The fault group the ECU reports under; the broker keys the set on it
/// (`engine-ecu:fault`) and the topic payload names it.
pub const FAULT_GROUP: &str = "engine-ecu";

/// The narrow bus surface [`crate::Service`] requires: implemented for both
/// synchronous [`Client`] (used directly by unit tests) and push-backed
/// [`MirroredClient`] (used by the shipped binary).
pub trait Bus {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError>;
    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, BusError>;
    fn fault_raise(&mut self, group: &str, code: &str, desc: &str) -> Result<bool, BusError>;
    fn fault_clear(&mut self, group: &str, code: &str) -> Result<bool, BusError>;
}

impl Bus for Client {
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

    fn fault_raise(&mut self, group: &str, code: &str, desc: &str) -> Result<bool, BusError> {
        Client::fault_raise(self, group, code, desc)
    }

    fn fault_clear(&mut self, group: &str, code: &str) -> Result<bool, BusError> {
        Client::fault_clear(self, group, code)
    }
}

impl Bus for MirroredClient {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError> {
        MirroredClient::state_get(self, key)
    }

    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, BusError> {
        MirroredClient::state_push(self, key, fields)
    }

    fn fault_raise(&mut self, group: &str, code: &str, desc: &str) -> Result<bool, BusError> {
        MirroredClient::fault_raise(self, group, code, desc)
    }

    fn fault_clear(&mut self, group: &str, code: &str) -> Result<bool, BusError> {
        MirroredClient::fault_clear(self, group, code)
    }
}

/// Subscription specification for the ECU service's [`MirroredClient`]: every
/// state key and field read by [`crate::Service`] is pushed into memory by the
/// broker instead of being polled on every tick.
pub fn mirror_spec() -> MirrorSpec {
    StateMirror::builder()
        .state(StateKey::Vehicle, "state")
        .state(StateKey::Vehicle, "engine-power")
        .state(StateKey::Vehicle, "main-power")
        .state(StateKey::Battery0, "state")
        .state(StateKey::Battery0, "temperature-state")
        .state(StateKey::Battery1, "state")
        .state(StateKey::Battery1, "temperature-state")
        .state(StateKey::Settings, "engine-ecu.boost")
        .state(StateKey::Settings, "engine-ecu.kers")
        .state(StateKey::Settings, "engine-ecu.kers-power")
        .state(StateKey::Settings, "engine-ecu.kers-power-dual")
        .build()
}
