//! Bus inputs watched by the battery FSM, kept current by subscription.
//!
//! Uses a single broker connection with one subscription per watched field and
//! a generation counter that reader workers wait on, avoiding periodic polling
//! when the bus is quiet.
//!
//! [`crate::service::Service::pump`] reads the bus directly for synchronous
//! tests; production feeds the same path through [`BusMirror::snapshot`].

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use scootie_bus::broker::Hash;
use scootie_bus::client::{Client, Notification};
use scootie_bus::state_keys_capnp::StateKey;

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

struct Inner {
    generation: u64,
    inputs: Inputs,
}

/// Current inputs plus a change counter. Cloneable by `Arc`.
pub struct BusMirror {
    inner: Mutex<Inner>,
    changed: Condvar,
}

impl Default for BusMirror {
    fn default() -> Self {
        BusMirror {
            inner: Mutex::new(Inner {
                generation: 0,
                inputs: Inputs::default(),
            }),
            changed: Condvar::new(),
        }
    }
}

impl BusMirror {
    pub fn new() -> Arc<BusMirror> {
        Arc::new(BusMirror::default())
    }

    pub fn generation(&self) -> u64 {
        self.inner.lock().unwrap().generation
    }

    pub fn snapshot(&self) -> Inputs {
        self.inner.lock().unwrap().inputs.clone()
    }

    /// Subscribe to every watched field, then seed the current values.
    ///
    /// Subscribe first: a change between the seed and the subscription would
    /// otherwise be lost. A delta queued during the seed is applied after it,
    /// which is harmless because the seed already holds the newest value.
    pub fn subscribe(&self, bus: &mut Client) -> Result<(), String> {
        for (key, field) in WATCHED {
            bus.state_subscribe(key, field)?;
        }
        let vehicle = bus.state_get(StateKey::Vehicle).unwrap_or_default();
        let aux = bus.state_get(StateKey::AuxBattery).unwrap_or_default();
        let settings = bus.state_get(StateKey::Settings).unwrap_or_default();
        {
            let mut inner = self.inner.lock().unwrap();
            inner.inputs = Inputs {
                vehicle,
                aux,
                settings,
            };
            inner.generation = inner.generation.wrapping_add(1);
        }
        self.changed.notify_all();
        Ok(())
    }

    /// Block until the generation differs from `seen`, or `timeout` elapses.
    /// Returns the generation observed on wake — the caller compares it.
    pub fn wait(&self, seen: u64, timeout: Duration) -> u64 {
        let inner = self.inner.lock().unwrap();
        let (inner, _) = self
            .changed
            .wait_timeout_while(inner, timeout, |i| i.generation == seen)
            .unwrap();
        inner.generation
    }

    /// Follow the bus until the process exits, re-subscribing after a failure.
    pub fn run(self: &Arc<Self>, mut bus: Client) {
        // The loop blocks in `next_notification`, which polls in 1 s slices and
        // returns `"broker idle"` when no notification arrives so callers can
        // stay responsive without treating a quiet bus as a lost session.
        bus.set_io_timeout(Duration::from_secs(3_600));
        loop {
            match bus.next_notification() {
                Ok(Notification::StateDelta { key, changed }) => self.apply(key, &changed),
                // The battery subscribes to state only.
                Ok(_) => {}
                Err(error) if error == "broker idle" => continue,
                Err(error) => {
                    log::warn!("battery inputs: bus subscription lost: {error}");
                    std::thread::sleep(Duration::from_millis(500));
                    if let Err(error) = self.subscribe(&mut bus) {
                        log::warn!("battery inputs: cannot re-subscribe: {error}");
                    }
                }
            }
        }
    }

    /// Merge one delta. The broker may report every field change of the key,
    /// so only the fields this service subscribed to count: an unrelated
    /// `vehicle:main-power` write must not wake both workers.
    fn apply(&self, key: StateKey, changed: &[(String, scootie_bus::broker::Val)]) {
        let watched: Vec<&str> = WATCHED
            .iter()
            .filter(|(k, _)| *k == key)
            .map(|(_, field)| *field)
            .collect();
        let mut any = false;
        {
            let mut inner = self.inner.lock().unwrap();
            for (field, value) in changed {
                if !watched.contains(&field.as_str()) {
                    continue;
                }
                let target = match key {
                    StateKey::Vehicle => &mut inner.inputs.vehicle,
                    StateKey::AuxBattery => &mut inner.inputs.aux,
                    StateKey::Settings => &mut inner.inputs.settings,
                    _ => break,
                };
                target.insert(field.clone(), value.clone());
                any = true;
            }
            if !any {
                return;
            }
            inner.generation = inner.generation.wrapping_add(1);
        }
        self.changed.notify_all();
    }
}
