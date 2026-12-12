//! The narrow slice of the bus the service uses. Production runs through
//! [`LiveBus`] (a [`scootie_bus::MirroredClient`] mirroring `Alarm` and
//! `PowerManager`), tests and the scenario harness pass `Client`
//! or a recording `FakeBus` double directly.

use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{
    DisconnectPolicy, MirroredClient, MirroredClientBuilder, RpcBus, StateBus, StateMirror,
    TopicBus,
};

/// State keys read by `scootie-motion` and kept hot in memory by [`LiveBus`].
pub const WATCHED_STATE_KEYS: &[StateKey] = &[StateKey::Alarm, StateKey::PowerManager];

/// Narrow bus surface used by `scootie-motion`: satisfied automatically by
/// both synchronous `Client` and push-backed `MirroredClient`.
pub trait Bus: StateBus + TopicBus + RpcBus {}

impl<T: StateBus + TopicBus + RpcBus + ?Sized> Bus for T {}

/// Production bus adapter for `scootie-motion`: writes, topic publishes and RPC
/// invocations/replies go through a single [`MirroredClient`] command socket,
/// while watched state keys (`Alarm`, `PowerManager`) are served in memory from
/// its push-based [`StateMirror`].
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
