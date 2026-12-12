//! The narrow slice of the bus the service uses, plus the state-key handles it
//! reads and writes and the push-mirror specification for the shipped binary.

use scootie_bus::mirror::MirrorSpec;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{FaultBus, StateBus, StateMirror};

/// The fault group the ECU reports under; the broker keys the set on it
/// (`engine-ecu:fault`) and the topic payload names it.
pub const FAULT_GROUP: &str = "engine-ecu";

/// The narrow bus surface [`crate::Service`] requires: satisfied automatically
/// by both synchronous `Client` and push-backed `MirroredClient`.
pub trait Bus: StateBus + FaultBus {}

impl<T: StateBus + FaultBus + ?Sized> Bus for T {}

/// Subscription specification for the ECU service's `MirroredClient`: full-hash
/// subscriptions for small state keys (`Vehicle`, `Battery0`, `Battery1`) so
/// `state_get` serves from memory, plus field-level subscriptions for the four
/// ECU settings read via `get_field`.
pub fn mirror_spec() -> MirrorSpec {
    StateMirror::builder()
        .state_all(StateKey::Vehicle)
        .state_all(StateKey::Battery0)
        .state_all(StateKey::Battery1)
        .state(StateKey::Settings, "engine-ecu.boost")
        .state(StateKey::Settings, "engine-ecu.kers")
        .state(StateKey::Settings, "engine-ecu.kers-power")
        .state(StateKey::Settings, "engine-ecu.kers-power-dual")
        .build()
}
