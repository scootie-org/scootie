//! The state keys, fault sets, queues, and bus abstraction the dashboard uses.
//!
//! In production (`applet/worker.rs`), [`MirroredClient`] pairs a [`Client`]
//! for writes/RPCs with a push-based [`StateMirror`] subscribed to all 20
//! watched [`StateKey`]s and all 3 active-fault sets. Watched reads
//! (`state_get`, `set_all`, and `backlight::Bus::get`) are served directly from
//! `StateMirror` in memory with zero broker polling round-trips per `pump()`.
//!
//! Unit and integration tests may pass `&mut Client` (which implements
//! [`UiBus`] directly without a mirror) or a custom implementation of the
//! composable [`scootie_bus`] capability traits.

use std::path::PathBuf;

use scootie_bus::broker::Val;
use scootie_bus::mirror::{MirrorSpec, WakeCallback};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{
    MirrorMeta, MirroredClient, QueueBus, RpcBus, SetBus, StateBus, StateMirror, StopHandle,
    TopicBus,
};

use crate::consts::{FAULT_BATTERY0, FAULT_BATTERY1, FAULT_ENGINE_ECU};

/// The hop-on command queue (`scooter:hop-on`): `engage`, `engage-learning`,
/// `release`, drained by `scootie-vehicle`.
pub const Q_HOP_ON: &str = "scooter:hop-on";

/// All 20 broker state hashes read by `Service::pump` (and `backlight::Service`).
pub const WATCHED_STATE_KEYS: [StateKey; 20] = [
    StateKey::Dashboard,
    StateKey::Vehicle,
    StateKey::EngineEcu,
    StateKey::Battery0,
    StateKey::Battery1,
    StateKey::AuxBattery,
    StateKey::CbBattery,
    StateKey::Scooter,
    StateKey::Navigation,
    StateKey::Gps,
    StateKey::Ble,
    StateKey::Internet,
    StateKey::Modem,
    StateKey::VersionMdb,
    StateKey::VersionDbc,
    StateKey::System,
    StateKey::Ota,
    StateKey::Keycard,
    StateKey::Trip,
    StateKey::Settings,
];

/// All 3 active-fault broker sets read by `Service::pump`.
pub const WATCHED_FAULT_SETS: [&str; 3] = [FAULT_ENGINE_ECU, FAULT_BATTERY0, FAULT_BATTERY1];

/// Build the [`MirrorSpec`] covering all 20 watched [`StateKey`]s and 3 fault sets.
pub fn mirror_spec(wake: Option<WakeCallback>) -> MirrorSpec {
    let mut builder = StateMirror::builder();
    for key in WATCHED_STATE_KEYS {
        builder = builder.state_all(key);
    }
    for set in WATCHED_FAULT_SETS {
        builder = builder.set(set);
    }
    if let Some(cb) = wake {
        builder = builder.wake_arc(cb);
    }
    builder.build()
}

/// Start a [`StateMirror`] subscribed to all 20 watched [`StateKey`]s and 3 fault sets.
pub fn start_mirror(
    socket: impl Into<PathBuf>,
    stop: StopHandle,
    wake: Option<WakeCallback>,
) -> StateMirror {
    StateMirror::start(socket, mirror_spec(wake), stop)
}

/// Composable bus capability supertrait required by [`crate::service::Service`].
///
/// Automatically satisfied by [`scootie_bus::client::Client`], [`MirroredClient`],
/// and any test double implementing the shared [`scootie_bus`] capability traits.
pub trait UiBus: StateBus + QueueBus + SetBus + TopicBus + RpcBus + MirrorMeta {}

impl<T: StateBus + QueueBus + SetBus + TopicBus + RpcBus + MirrorMeta + ?Sized> UiBus for T {}

impl crate::backlight::Bus for MirroredClient {
    fn get(&mut self, key: StateKey, field: &str) -> Result<Option<String>, String> {
        StateBus::get_field(self, key, field).map_err(Into::into)
    }

    fn set(&mut self, key: StateKey, field: &str, value: &str) -> Result<(), String> {
        StateBus::state_push(
            self,
            key,
            &[(field.to_string(), Val::Text(value.to_string()))],
        )
        .map(|_| ())
        .map_err(Into::into)
    }
}
