//! The narrow slice of the bus the service uses, plus the state-key handles it
//! reads and writes. Callers pass the shipped `scootie-bus` client directly —
//! there is one implementation, so no trait.

/// The fault group the ECU reports under; the broker keys the set on it
/// (`engine-ecu:fault`) and the topic payload names it.
pub const FAULT_GROUP: &str = "engine-ecu";

