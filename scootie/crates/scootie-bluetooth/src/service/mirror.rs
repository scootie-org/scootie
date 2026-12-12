//! Push-based [`StateMirror`] backing for [`super::Service`].
//!
//! Subscribes to every broker state key and set that the service loop reads so
//! production runs make zero polling `state_get` / `state_get_gen` / `set_all`
//! broker RPCs on their timer loop.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::{BusError, Client};
use scootie_bus::mirror::{MirrorSpec, StateMirror};
use scootie_bus::state_keys_capnp::StateKey;

use crate::consts::Q_BLUETOOTH;

/// Every [`StateKey`] mirrored in memory for `scootie-bluetooth`.
///
/// Covers all `WATCH` keys (`service/outbound.rs`) plus every additional key
/// read by `service/{mod,rtc,tunnel,ota_host,dfu_host}.rs`.
pub const MIRRORED_KEYS: &[StateKey] = &[
    // `WATCH` keys
    StateKey::Vehicle,
    StateKey::EngineEcu,
    StateKey::System,
    StateKey::Battery0,
    StateKey::Battery1,
    StateKey::PowerManager,
    StateKey::Navigation,
    StateKey::Keycard,
    StateKey::Alarm,
    StateKey::Ble,
    // Additional service keys
    StateKey::Ota,
    StateKey::Clock,
    StateKey::VersionMdb,
    StateKey::VersionDbc,
    StateKey::Dashboard,
    StateKey::Settings,
];

/// Every broker set mirrored in memory for `scootie-bluetooth`.
pub const MIRRORED_SETS: &[&str] = &["power:inhibits"];

/// Every broker command queue subscribed for push readiness (`QueueReady`).
pub const MIRRORED_QUEUES: &[&str] = &[Q_BLUETOOTH];

/// Build the [`MirrorSpec`] for `scootie-bluetooth`.
pub fn mirror_spec() -> MirrorSpec {
    let mut builder = StateMirror::builder();
    for &key in MIRRORED_KEYS {
        builder = builder.state_all(key);
    }
    for &set in MIRRORED_SETS {
        builder = builder.set(set);
    }
    for &queue in MIRRORED_QUEUES {
        builder = builder.queue(queue);
    }
    builder.build()
}

pub(super) fn is_mirrored_key(key: StateKey) -> bool {
    MIRRORED_KEYS.contains(&key)
}

pub(super) fn is_mirrored_set(set: &str) -> bool {
    MIRRORED_SETS.contains(&set)
}

/// Read `key` from `mirror` in memory when connected and mirrored, otherwise
/// fall back to `bus.state_get(key)`.
pub(super) fn mirror_state_get(
    mirror: Option<&StateMirror>,
    bus: &mut Client,
    key: StateKey,
) -> Result<Hash, BusError> {
    if let Some(m) = mirror {
        if m.is_connected() && is_mirrored_key(key) {
            return Ok(m.get_hash(key));
        }
    }
    bus.state_get(key)
}

/// Read `set` membership from `mirror` in memory when connected and mirrored,
/// otherwise fall back to `bus.set_all(set)`.
pub(super) fn mirror_set_all(
    mirror: Option<&StateMirror>,
    bus: &mut Client,
    set: &str,
) -> Result<Vec<String>, BusError> {
    if let Some(m) = mirror {
        if m.is_connected() && is_mirrored_set(set) {
            return Ok(m.get_set(set).into_iter().collect());
        }
    }
    bus.set_all(set)
}

/// In-memory cache backed by [`StateMirror`], tracking per-field change
/// generations derived from [`StateMirror::generation`] so unrelated key
/// updates never trigger false re-emits in `forward_watched`.
pub(super) struct MirrorCache {
    mirror: StateMirror,
    field_gens: BTreeMap<(StateKey, String), (Val, u64)>,
}

impl MirrorCache {
    pub(super) fn new(mirror: StateMirror) -> Self {
        Self {
            mirror,
            field_gens: BTreeMap::new(),
        }
    }

    pub(super) fn mirror(&self) -> &StateMirror {
        &self.mirror
    }

    pub(super) fn generation(&self) -> u64 {
        self.mirror.generation()
    }

    pub(super) fn wait_change(&self, since_gen: u64, timeout: Duration) -> u64 {
        self.mirror.wait_change(since_gen, timeout)
    }

    pub(super) fn take_dirty_queues(&self) -> Option<BTreeSet<String>> {
        (self.mirror.is_connected() && self.mirror.watches_any_queue())
            .then(|| self.mirror.take_dirty_queues())
    }

    pub(super) fn state_get(&self, key: StateKey) -> Option<Hash> {
        if self.mirror.is_connected() && is_mirrored_key(key) {
            Some(self.mirror.get_hash(key))
        } else {
            None
        }
    }

    pub(super) fn state_get_gen(&mut self, key: StateKey) -> Option<(Hash, BTreeMap<String, u64>)> {
        if !self.mirror.is_connected() || !is_mirrored_key(key) {
            return None;
        }
        let mgen = self.mirror.generation();
        let hash = self.mirror.get_hash(key);
        // Drop fields that disappeared from the mirrored hash so a later
        // re-appearance receives a fresh generation.
        self.field_gens
            .retain(|(k, f), _| *k != key || hash.contains_key(f));

        let mut gens = BTreeMap::new();
        for (field, val) in &hash {
            let gen = match self.field_gens.get(&(key, field.clone())) {
                Some((prev_val, prev_gen)) if prev_val == val => *prev_gen,
                _ => {
                    self.field_gens
                        .insert((key, field.clone()), (val.clone(), mgen));
                    mgen
                }
            };
            gens.insert(field.clone(), gen);
        }
        Some((hash, gens))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::outbound::WATCH;
    use scootie_bus::broker::Broker;
    use scootie_bus::settings::Schema;
    use scootie_bus::StopHandle;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    #[test]
    fn mirror_spec_covers_every_watched_key_and_set() {
        let spec = mirror_spec();
        for (key, _) in WATCH {
            assert!(
                is_mirrored_key(*key),
                "WATCH key {key:?} missing from MIRRORED_KEYS"
            );
            assert!(
                spec.state_keys
                    .iter()
                    .any(|(k, field)| k == key && field.is_empty()),
                "WATCH key {key:?} missing whole-hash subscription in mirror_spec"
            );
        }
        for required in [
            StateKey::Ota,
            StateKey::Clock,
            StateKey::Keycard,
            StateKey::PowerManager,
            StateKey::VersionMdb,
            StateKey::VersionDbc,
            StateKey::Vehicle,
            StateKey::Dashboard,
            StateKey::Settings,
        ] {
            assert!(
                spec.state_keys
                    .iter()
                    .any(|(k, field)| *k == required && field.is_empty()),
                "required key {required:?} missing from mirror_spec"
            );
        }
        assert!(
            spec.sets.iter().any(|s| s == "power:inhibits"),
            "power:inhibits missing from mirror_spec"
        );
        assert!(
            spec.queues.iter().any(|q| q == Q_BLUETOOTH),
            "Q_BLUETOOTH missing from mirror_spec"
        );
    }

    #[test]
    fn mirror_cache_serves_state_and_preserves_per_field_generations() {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("scootie-bt-mirror-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("bus.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let broker = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
        broker.seed_settings().unwrap();
        let served = Arc::clone(&broker);
        std::thread::spawn(move || {
            let _ = scootie_bus::broker::serve(served, listener);
        });

        let mut writer = Client::connect(&socket).unwrap();
        writer
            .state_push(
                StateKey::Vehicle,
                &[("state".into(), Val::Text("parked".into()))],
            )
            .unwrap();
        writer
            .state_push(
                StateKey::Battery0,
                &[("charge".into(), Val::Text("80".into()))],
            )
            .unwrap();
        writer.set_add("power:inhibits", "ble-ota").unwrap();

        let stop = StopHandle::new().unwrap();
        let mirror = StateMirror::start(&socket, mirror_spec(), stop.clone());
        assert!(mirror.wait_connected(Duration::from_secs(2)));

        let mut cache = MirrorCache::new(mirror);
        let (v_hash, v_gens) = cache.state_get_gen(StateKey::Vehicle).unwrap();
        assert_eq!(
            v_hash.get("state").map(|v| v.to_string()).as_deref(),
            Some("parked")
        );
        let v_gen_1 = v_gens["state"];

        let (b_hash, b_gens) = cache.state_get_gen(StateKey::Battery0).unwrap();
        assert_eq!(
            b_hash.get("charge").map(|v| v.to_string()).as_deref(),
            Some("80")
        );
        let b_gen_1 = b_gens["charge"];

        assert_eq!(
            mirror_set_all(Some(cache.mirror()), &mut writer, "power:inhibits").unwrap(),
            vec!["ble-ota".to_string()]
        );

        // Updating Battery0.charge must advance Battery0's generation without
        // disturbing Vehicle.state's generation.
        let before = cache.generation();
        writer
            .state_push(
                StateKey::Battery0,
                &[("charge".into(), Val::Text("79".into()))],
            )
            .unwrap();
        let after = cache.wait_change(before, Duration::from_secs(2));
        assert!(after > before);

        let (_, v_gens_2) = cache.state_get_gen(StateKey::Vehicle).unwrap();
        assert_eq!(
            v_gens_2["state"], v_gen_1,
            "unrelated key must keep its generation"
        );
        let (b_hash_2, b_gens_2) = cache.state_get_gen(StateKey::Battery0).unwrap();
        assert_eq!(
            b_hash_2.get("charge").map(|v| v.to_string()).as_deref(),
            Some("79")
        );
        assert!(
            b_gens_2["charge"] > b_gen_1,
            "changed field must advance its generation"
        );

        stop.stop();
        drop(cache);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn service_with_attached_mirror_forwards_changes_without_unrelated_reemits() {
        use crate::cbor;
        use crate::consts::*;
        use crate::link::{LinkError, NrfLink};
        use crate::service::{Config, Service};
        use crate::usock::Decoder;

        #[derive(Default)]
        struct CaptureLink {
            written: Vec<(u16, u16)>,
        }
        impl NrfLink for CaptureLink {
            fn open(&mut self) -> Result<(), LinkError> {
                Ok(())
            }
            fn close(&mut self) {}
            fn write(&mut self, bytes: &[u8]) -> Result<(), LinkError> {
                let mut dec = Decoder::new();
                let mut frames = Vec::new();
                dec.push(bytes, &mut frames);
                for f in frames {
                    if let Ok(entries) = cbor::decode(&f.payload) {
                        for e in entries {
                            self.written.push((e.msg_type, e.subtype));
                        }
                    }
                }
                Ok(())
            }
            fn read(&mut self) -> Result<Option<Vec<u8>>, LinkError> {
                Ok(None)
            }
            fn pace(&mut self, _ms: u64) {}
        }

        static SEQ: AtomicU32 = AtomicU32::new(1000);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("scootie-bt-svc-mirror-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("bus.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let broker = Arc::new(Broker::new(Schema::load(), dir.join("settings.toml")));
        broker.seed_settings().unwrap();
        let served = Arc::clone(&broker);
        std::thread::spawn(move || {
            let _ = scootie_bus::broker::serve(served, listener);
        });

        let mut writer = Client::connect(&socket).unwrap();
        writer
            .state_push(
                StateKey::Vehicle,
                &[("state".into(), Val::Text("parked".into()))],
            )
            .unwrap();
        writer
            .state_push(
                StateKey::Battery0,
                &[("charge".into(), Val::Text("85".into()))],
            )
            .unwrap();

        let mut bus = Client::connect(&socket).unwrap();
        let stop = StopHandle::new().unwrap();
        let mirror = StateMirror::start(&socket, mirror_spec(), stop.clone());
        assert!(mirror.wait_connected(Duration::from_secs(2)));

        let mut svc = Service::new(Config::default());
        svc.attach_mirror(mirror);
        let mut link = CaptureLink::default();

        // First pump forwards both seeded fields from the mirror.
        svc.pump(&mut bus, &mut link).unwrap();
        let vehicle_count = link
            .written
            .iter()
            .filter(|&&(t, s)| t == T_VEHICLE_STATE && s == T_VEHICLE_STATE + S_VEHICLE_STATE)
            .count();
        let charge_count = link
            .written
            .iter()
            .filter(|&&(t, s)| t == T_BATTERY && s == T_BATTERY + S_BAT_SLOT0_CHARGE)
            .count();
        assert_eq!(vehicle_count, 1);
        assert_eq!(charge_count, 1);

        // Updating only Battery0.charge must emit only Battery0.charge, not Vehicle.state.
        let before = svc.mirror_generation();
        writer
            .state_push(
                StateKey::Battery0,
                &[("charge".into(), Val::Text("84".into()))],
            )
            .unwrap();
        svc.wait_for_mirror_change(before, Duration::from_secs(2));
        assert!(svc.mirror_generation() > before);

        link.written.clear();
        svc.pump(&mut bus, &mut link).unwrap();
        let vehicle_reemits = link
            .written
            .iter()
            .filter(|&&(t, s)| t == T_VEHICLE_STATE && s == T_VEHICLE_STATE + S_VEHICLE_STATE)
            .count();
        let charge_emits = link
            .written
            .iter()
            .filter(|&&(t, s)| t == T_BATTERY && s == T_BATTERY + S_BAT_SLOT0_CHARGE)
            .count();
        assert_eq!(
            vehicle_reemits, 0,
            "unrelated Vehicle.state must not re-emit"
        );
        assert_eq!(charge_emits, 1, "changed Battery0.charge must emit");

        stop.stop();
        svc.detach_mirror();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
