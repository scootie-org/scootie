//! Bus inputs watched by the battery FSM, kept current by subscription.
//!
//! Delegates to [`scootie_bus::StateMirror`] over a single broker connection
//! with one subscription per watched field and a generation counter that reader
//! workers wait on, avoiding periodic polling when the bus is quiet.
//!
//! [`crate::service::Service::pump`] reads the bus directly for synchronous
//! tests; production feeds the same path through [`BusMirror::snapshot`].

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use scootie_bus::broker::{Hash, Val};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::StateMirror;

/// Every field the service reacts to.
pub const WATCHED: [(StateKey, &str); 8] = [
    (StateKey::Vehicle, "state"),
    (StateKey::Vehicle, "seatbox:lock"),
    (StateKey::AuxBattery, "voltage"),
    (
        StateKey::Settings,
        "scooter.battery-keep-active-on-seatbox-open",
    ),
    (StateKey::Settings, "scooter.max-voltage-delta"),
    (
        StateKey::Settings,
        "scooter.battery-aux-low-keep-active-enter-mv",
    ),
    (
        StateKey::Settings,
        "scooter.battery-aux-low-keep-active-exit-mv",
    ),
    (StateKey::Settings, "scooter.dual-battery"),
];

/// The three hashes the FSM consults, as one value.
#[derive(Clone, Debug, Default)]
pub struct Inputs {
    pub vehicle: Hash,
    pub aux: Hash,
    pub settings: Hash,
}

fn to_hash(fields: BTreeMap<String, String>) -> Hash {
    fields.into_iter().map(|(k, v)| (k, Val::Text(v))).collect()
}

/// Current inputs plus a change counter, backed by [`StateMirror`].
/// Cloneable by `Arc`.
pub struct BusMirror {
    inner: StateMirror,
}

impl BusMirror {
    /// Start the background subscriber against `socket` for every field in
    /// [`WATCHED`]. Setting `stop` (or calling [`BusMirror::stop`]) exits the
    /// background thread and wakes waiters.
    pub fn start(socket: impl Into<PathBuf>, stop: Arc<AtomicBool>) -> Arc<BusMirror> {
        let mut builder = StateMirror::builder();
        for &(key, field) in &WATCHED {
            builder = builder.state(key, field);
        }
        Arc::new(BusMirror {
            inner: builder.start(socket, stop),
        })
    }

    pub fn generation(&self) -> u64 {
        self.inner.generation()
    }

    pub fn snapshot(&self) -> Inputs {
        Inputs {
            vehicle: to_hash(self.inner.get_state(StateKey::Vehicle)),
            aux: to_hash(self.inner.get_state(StateKey::AuxBattery)),
            settings: to_hash(self.inner.get_state(StateKey::Settings)),
        }
    }

    /// Block until the generation differs from `seen`, the mirror stops, or
    /// `timeout` elapses. Returns the generation observed on wake — the caller
    /// compares it.
    pub fn wait(&self, seen: u64, timeout: Duration) -> u64 {
        self.inner.wait_change(seen, timeout)
    }

    /// Signal the background subscriber thread to exit, wake any waiters, and
    /// join the subscriber thread.
    pub fn stop(&self) {
        self.inner.stop();
    }
}
