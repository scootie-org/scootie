//! TELEM emission.
//!
//! The registry (`schema/ble-signals.toml`) is compiled in; the service holds
//! one whole-key subscription per registry key, caches what the bus publishes
//! and packs changed rows into TELEM messages at the rate the registry and the
//! subscription allow.

use std::collections::{BTreeMap, BTreeSet};

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::Client;
use scootie_bus::state_key_from_wire;
use scootie_bus::state_keys_capnp::StateKey;

use crate::ble_cbor::{self, Value};
use crate::consts::*;
use crate::mux::TELEM_MIN_FRAGMENT;
use crate::signal_registry::{Registry, RegistryError, Signal, SignalType};

/// At most this many signals ride one TELEM message.
pub const MAX_SIGNALS_PER_MESSAGE: usize = 16;
/// The service tick telemetry is driven from.
pub const TELEM_TICK_MS: u64 = 100;
/// `enum` values not in the registry are sent as this index.
pub const ENUM_UNKNOWN: u64 = 255;

/// The telemetry engine.
pub struct Telemetry {
    registry: Registry,
    /// Signal id → requested Hz (already clamped to `max_hz`).
    subs: BTreeMap<u16, u8>,
    /// Last emission of each signal, on the service clock.
    last: BTreeMap<u16, u64>,
    /// The last hash seen per state key.
    cache: BTreeMap<StateKey, Hash>,
    /// Rows whose value changed since their last emission.
    dirty: BTreeSet<u16>,
    /// The next messages are a full snapshot (`f = true`).
    full: bool,
    /// Whether `bus` has already subscribed to the registry's state keys.
    bus_subscribed: bool,
    seq: u32,
}

impl Telemetry {
    pub fn new() -> Result<Telemetry, RegistryError> {
        Ok(Telemetry {
            registry: Registry::load()?,
            subs: BTreeMap::new(),
            last: BTreeMap::new(),
            cache: BTreeMap::new(),
            dirty: BTreeSet::new(),
            full: false,
            bus_subscribed: false,
            seq: 0,
        })
    }

    /// An empty telemetry engine with no registered signals (fallback when the
    /// compiled-in registry cannot be loaded).
    pub fn empty() -> Telemetry {
        Telemetry {
            registry: Registry::default(),
            subs: BTreeMap::new(),
            last: BTreeMap::new(),
            cache: BTreeMap::new(),
            dirty: BTreeSet::new(),
            full: false,
            bus_subscribed: false,
            seq: 0,
        }
    }

    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    pub fn subscription(&self) -> &BTreeMap<u16, u8> {
        &self.subs
    }

    /// Signal ids in registry order (the `session.capabilities` list).
    pub fn signal_ids(&self) -> Vec<u16> {
        self.registry.rows().iter().map(|r| r.id).collect()
    }

    /// Every state key the registry reads, deduplicated.
    pub fn state_keys(&self) -> Vec<StateKey> {
        let mut keys: Vec<StateKey> = self
            .registry
            .rows()
            .iter()
            .filter_map(|r| state_key_from_wire(&r.key))
            .collect();
        keys.sort_by_key(|k| *k as i32);
        keys.dedup();
        keys
    }

    /// Subscribe every changed state key (whole hash, no field filter).
    /// Idempotent per `Telemetry` instance; broker reconnects replay remembered
    /// subscriptions automatically inside `Client`.
    pub fn subscribe_bus(&mut self, bus: &mut Client) -> Result<(), String> {
        if self.bus_subscribed {
            return Ok(());
        }
        for key in self.state_keys() {
            bus.state_subscribe(key, "")?;
        }
        self.bus_subscribed = true;
        Ok(())
    }

    /// Load the current value of every subscribed key (the snapshot source).
    pub fn prime(&mut self, bus: &mut Client) {
        for key in self.state_keys() {
            if let Ok(hash) = bus.state_get(key) {
                self.cache.insert(key, hash);
            }
        }
        self.dirty.extend(self.subs.keys().copied());
    }

    /// The default set installed at `session.hello`: every row with Hz > 0.
    pub fn install_defaults(&mut self) {
        self.subs.clear();
        for row in self.registry.defaults() {
            let hz = row.default_hz.min(row.max_hz);
            if hz > 0 {
                self.subs.insert(row.id, hz);
            }
        }
        self.last.clear();
        self.dirty = self.subs.keys().copied().collect();
        self.full = true;
    }

    /// `telemetry.subscribe`: replace the whole set; `hz = 0` removes a signal.
    pub fn subscribe(&mut self, signals: &Value) -> Result<(), u16> {
        let Some(entries) = signals.get("signals") else {
            return Err(E_INVALID);
        };
        let Value::Map(pairs) = entries else {
            return Err(E_INVALID);
        };
        let mut next = BTreeMap::new();
        for (key, value) in pairs {
            let id = key.as_u16().ok_or(E_INVALID)?;
            let hz = value.as_u8().ok_or(E_INVALID)?;
            let Some(row) = self.registry.get(id) else {
                return Err(E_INVALID);
            };
            if hz == 0 {
                continue;
            }
            if row.max_hz == 0 {
                return Err(E_INVALID);
            }
            // An out-of-table rate is clamped to the row's max_hz,
            // never rejected.
            next.insert(id, hz.min(row.max_hz));
        }
        self.subs = next;
        self.last.clear();
        self.dirty = self.subs.keys().copied().collect();
        self.full = true;
        Ok(())
    }

    pub fn unsubscribe(&mut self) {
        self.subs.clear();
        self.last.clear();
        self.dirty.clear();
        self.full = false;
    }

    /// `telemetry.snapshot`: everything subscribed follows with `f = true`.
    pub fn request_snapshot(&mut self) {
        self.dirty = self.subs.keys().copied().collect();
        self.full = true;
    }

    /// Session end: drop subscriptions and cache (a new session re-primes).
    pub fn reset(&mut self) {
        self.unsubscribe();
        self.cache.clear();
        self.seq = 0;
    }

    /// Fold one `Notification::StateDelta` into the cache and the dirty set.
    pub fn on_state_delta(&mut self, key: StateKey, changed: &[(String, Val)]) {
        let hash = self.cache.entry(key).or_default();
        for (field, value) in changed {
            hash.insert(field.clone(), value.clone());
        }
        for row in self.registry.rows() {
            if !self.subs.contains_key(&row.id) {
                continue;
            }
            let Some(row_key) = state_key_from_wire(&row.key) else {
                continue;
            };
            if row_key != key {
                continue;
            }
            if changed.iter().any(|(field, _)| *field == row.field) {
                self.dirty.insert(row.id);
            }
        }
    }

    /// The next moment a subscribed row is due.
    pub fn next_deadline(&self) -> Option<u64> {
        self.subs
            .iter()
            .filter_map(|(id, hz)| {
                let interval = self.interval(*id, *hz);
                self.last.get(id).map(|last| last + interval)
            })
            .min()
    }

    fn interval(&self, id: u16, requested: u8) -> u64 {
        let max_hz = self.registry.get(id).map(|r| r.max_hz).unwrap_or(requested);
        let max = if max_hz == 0 { 0 } else { 1000 / max_hz as u64 };
        let want = 1000 / requested.max(1) as u64;
        TELEM_TICK_MS.max(max.max(want))
    }

    fn due(&self, now_ms: u64, id: u16, hz: u8) -> bool {
        match self.last.get(&id) {
            None => true,
            Some(last) => now_ms >= last.saturating_add(self.interval(id, hz)),
        }
    }

    /// Produce the TELEM payloads due at `now_ms`. Returns CBOR bytes ready for
    /// [`crate::mux::Mux::send_telem`].
    pub fn tick(&mut self, now_ms: u64, max_fragment: u16) -> Vec<Vec<u8>> {
        if max_fragment < TELEM_MIN_FRAGMENT || self.subs.is_empty() {
            return Vec::new();
        }
        if self.full {
            let values: Vec<(u16, Value)> = self
                .subs
                .keys()
                .filter_map(|id| self.current(*id).map(|value| (*id, value)))
                .collect();
            let (payloads, emitted) = self.pack(now_ms, max_fragment, true, values);
            for id in emitted {
                self.last.insert(id, now_ms);
                self.dirty.remove(&id);
            }
            self.full = false;
            return payloads;
        }
        let mut values = Vec::new();
        for (id, hz) in &self.subs {
            if !self.dirty.contains(id) || !self.due(now_ms, *id, *hz) {
                continue;
            }
            match self.current(*id) {
                Some(value) => values.push((*id, value)),
                None => {
                    self.dirty.remove(id);
                }
            }
        }
        let (payloads, emitted) = self.pack(now_ms, max_fragment, false, values);
        for id in emitted {
            self.last.insert(id, now_ms);
            self.dirty.remove(&id);
        }
        payloads
    }

    /// Fit `values` into messages of at most 16 signals that each fit one
    /// fragment. Returns the payloads and the ids actually sent; anything that
    /// did not fit stays dirty for the next tick.
    fn pack(
        &mut self,
        now_ms: u64,
        max_fragment: u16,
        full: bool,
        values: Vec<(u16, Value)>,
    ) -> (Vec<Vec<u8>>, Vec<u16>) {
        let mut out = Vec::new();
        let mut emitted = Vec::new();
        let mut batch: Vec<(u16, Value)> = Vec::new();
        for (id, value) in values {
            batch.push((id, value));
            // The 6-byte fragment header rides in front of every TELEM
            // payload: size the message so `Mux::send_telem` keeps it.
            let budget = usize::from(max_fragment).saturating_sub(crate::mux::FRAG_HEADER);
            let fits = encoded_len(self.seq, now_ms, full, &batch) <= budget;
            if fits && batch.len() >= MAX_SIGNALS_PER_MESSAGE {
                let encoded = encode_message(self.seq, now_ms, full, &batch);
                self.seq = self.seq.wrapping_add(1);
                out.push(encoded);
                emitted.extend(batch.iter().map(|(id, _)| *id));
                batch.clear();
            } else if !fits {
                // The newest signal overflowed this message: send the rest and
                // leave the newcomer dirty for the next tick.
                if let Some((dropped, _)) = batch.pop() {
                    if !batch.is_empty() {
                        let encoded = encode_message(self.seq, now_ms, full, &batch);
                        self.seq = self.seq.wrapping_add(1);
                        out.push(encoded);
                        emitted.extend(batch.iter().map(|(id, _)| *id));
                        batch.clear();
                    }
                    self.dirty.insert(dropped);
                }
            }
        }
        if !batch.is_empty() {
            let encoded = encode_message(self.seq, now_ms, full, &batch);
            self.seq = self.seq.wrapping_add(1);
            out.push(encoded);
            emitted.extend(batch.iter().map(|(id, _)| *id));
        }
        (out, emitted)
    }

    /// The adapted wire value of one signal from the cache.
    fn current(&self, id: u16) -> Option<Value> {
        let row = self.registry.get(id)?;
        let key = state_key_from_wire(&row.key)?;
        let hash = self.cache.get(&key)?;
        let value = hash.get(&row.field)?;
        adapt(row, value)
    }
}

fn encode_message(seq: u32, now_ms: u64, full: bool, values: &[(u16, Value)]) -> Vec<u8> {
    let entries: Vec<(Value, Value)> = values
        .iter()
        .map(|(id, value)| (Value::U64(*id as u64), value.clone()))
        .collect();
    let map_entries = vec![
        (Value::Text("s".into()), Value::U64(seq as u64)),
        (Value::Text("t".into()), Value::U64(now_ms)),
        (Value::Text("f".into()), Value::Bool(full)),
        (Value::Text("v".into()), Value::Map(entries)),
    ];
    ble_cbor::encode(&Value::Map(map_entries))
}

fn encoded_len(seq: u32, now_ms: u64, full: bool, values: &[(u16, Value)]) -> usize {
    encode_message(seq, now_ms, full, values).len()
}

/// Type adapter: the registry declares what the app wants; the producer's
/// storage type does not matter.
pub fn adapt(row: &Signal, value: &Val) -> Option<Value> {
    match row.ty {
        SignalType::Text => Some(Value::Text(render_text(value))),
        SignalType::Int => match value {
            Val::Int(i) => Some(if *i < 0 {
                Value::I64(*i)
            } else {
                Value::U64(*i as u64)
            }),
            Val::Text(t) => t.parse::<i64>().ok().map(|i| {
                if i < 0 {
                    Value::I64(i)
                } else {
                    Value::U64(i as u64)
                }
            }),
            _ => None,
        },
        SignalType::Bool => match value {
            Val::Bool(b) => Some(Value::Bool(*b)),
            Val::Text(t) if t == "true" => Some(Value::Bool(true)),
            Val::Text(t) if t == "false" => Some(Value::Bool(false)),
            _ => None,
        },
        SignalType::Float => match value {
            Val::Float(f) => Some(Value::Float(*f)),
            Val::Int(i) => Some(Value::Float(*i as f64)),
            Val::Text(t) => t.parse::<f64>().ok().map(Value::Float),
            _ => None,
        },
        SignalType::Enum => {
            let index = match value {
                Val::Text(t) => row.enum_values.iter().position(|v| v == t),
                Val::Int(i) if *i >= 0 => row.enum_values.get(*i as usize).map(|_| *i as usize),
                _ => None,
            };
            Some(Value::U64(index.map(|i| i as u64).unwrap_or(ENUM_UNKNOWN)))
        }
    }
}

/// `text` renders any producer storage type.
fn render_text(value: &Val) -> String {
    match value {
        Val::Text(t) => t.clone(),
        Val::Int(i) => i.to_string(),
        Val::Bool(b) => b.to_string(),
        Val::Float(f) => format!("{f}"),
        Val::Absent => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ble_cbor::Value;

    fn telem() -> Telemetry {
        Telemetry::new().unwrap()
    }

    fn decode_all(payloads: &[Vec<u8>]) -> Vec<Value> {
        payloads
            .iter()
            .map(|p| ble_cbor::decode(p).unwrap())
            .collect()
    }

    #[test]
    fn registry_shape_is_the_plan() {
        let t = telem();
        assert_eq!(t.registry().rows().len(), 80);
        // Two reserved ids sit between 0x0A04 and 0x0A07 → 82 ids covered.
        assert_eq!(t.signal_ids().len(), 80);
        assert!(t.registry().get(0x0A05).is_none());
        assert!(t.registry().get(0x0A06).is_none());
        for row in t.registry().rows() {
            assert!(
                state_key_from_wire(&row.key).is_some(),
                "wire key {} resolves",
                row.key
            );
        }
    }

    #[test]
    fn text_42_in_a_battery_slot_emits_an_int() {
        let mut t = telem();
        t.install_defaults();
        t.on_state_delta(
            StateKey::Battery0,
            &[("charge".to_string(), Val::Text("42".to_string()))],
        );
        let payloads = t.tick(0, 244);
        assert!(!payloads.is_empty());
        let messages = decode_all(&payloads);
        let found: Vec<Value> = messages
            .iter()
            .flat_map(|m| match m.get("v") {
                Some(Value::Map(entries)) => entries
                    .iter()
                    .filter(|(k, _)| k.as_u64() == Some(0x0302))
                    .map(|(_, v)| v.clone())
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .collect();
        assert_eq!(found, vec![Value::U64(42)], "text \"42\" becomes an int");
    }

    #[test]
    fn subscribe_rpm_ten_hz_gives_one_snapshot_then_rate_limited_deltas() {
        let mut t = telem();
        // Prime the cache as `prime(bus)` would.
        t.on_state_delta(StateKey::EngineEcu, &[("rpm".to_string(), Val::Int(1200))]);
        let request = Value::Map(vec![(
            Value::Text("signals".into()),
            Value::Map(vec![(Value::U64(0x0203), Value::U64(10))]),
        )]);
        t.subscribe(&request).unwrap();
        assert_eq!(t.subscription().get(&0x0203), Some(&10));
        let snapshot = t.tick(0, 244);
        assert_eq!(snapshot.len(), 1, "one full snapshot");
        let msg = ble_cbor::decode(&snapshot[0]).unwrap();
        assert_eq!(msg.bool_field("f"), Some(true));
        // The map key is a uint, so look it up structurally.
        let v = msg.get("v").unwrap();
        let rpm = match v {
            Value::Map(e) => e
                .iter()
                .find(|(k, _)| k.as_u64() == Some(0x0203))
                .map(|(_, v)| v.clone()),
            _ => None,
        };
        assert_eq!(rpm, Some(Value::U64(1200)));

        // Changes at 10 ms intervals may only emit once per 100 ms.
        for at in (10u64..100).step_by(10) {
            t.on_state_delta(
                StateKey::EngineEcu,
                &[("rpm".to_string(), Val::Int(at as i64))],
            );
            assert!(t.tick(at, 244).is_empty(), "too soon at {at} ms");
        }
        t.on_state_delta(StateKey::EngineEcu, &[("rpm".to_string(), Val::Int(1300))]);
        let delta = t.tick(100, 244);
        assert_eq!(delta.len(), 1);
        let msg = ble_cbor::decode(&delta[0]).unwrap();
        assert_eq!(msg.bool_field("f"), Some(false));
        match msg.get("v") {
            Some(Value::Map(e)) => {
                assert_eq!(e.len(), 1, "only the changed signal");
                assert_eq!(e[0].1, Value::U64(1300));
            }
            other => panic!("missing v: {other:?}"),
        }
    }

    #[test]
    fn a_delta_on_engine_ecu_contains_only_the_changed_ids() {
        let mut t = telem();
        t.install_defaults();
        t.on_state_delta(
            StateKey::EngineEcu,
            &[
                ("rpm".to_string(), Val::Int(900)),
                ("speed".to_string(), Val::Int(12)),
            ],
        );
        // First tick is the default full snapshot; discard it.
        let _ = t.tick(0, 244);
        t.on_state_delta(StateKey::EngineEcu, &[("rpm".to_string(), Val::Int(950))]);
        let payloads = t.tick(500, 244);
        let mut ids = Vec::new();
        for msg in decode_all(&payloads) {
            if let Some(Value::Map(entries)) = msg.get("v") {
                ids.extend(entries.iter().filter_map(|(k, _)| k.as_u64()));
            }
        }
        assert!(ids.contains(&0x0203), "rpm is in the delta");
        assert!(!ids.contains(&0x0204), "speed did not change");
    }

    #[test]
    fn no_telemetry_below_mtu_99() {
        let mut t = telem();
        t.install_defaults();
        t.on_state_delta(StateKey::EngineEcu, &[("rpm".to_string(), Val::Int(1))]);
        assert!(t.tick(0, 20).is_empty(), "max_fragment 20 < 96");
        let mut session = crate::mux::Session::new(PATH_OWNER, "id", 23);
        assert!(!session.telemetry_enabled());
        session.set_mtu(247);
        assert!(session.telemetry_enabled());
    }

    #[test]
    fn enum_unknown_is_255_and_subscribe_rejects_unknown_ids() {
        let mut t = telem();
        t.install_defaults();
        t.on_state_delta(
            StateKey::Vehicle,
            &[("seatbox:lock".to_string(), Val::Text("ajar".to_string()))],
        );
        let payloads = t.tick(0, 244);
        let mut found = None;
        for msg in decode_all(&payloads) {
            if let Some(Value::Map(entries)) = msg.get("v") {
                for (k, v) in entries {
                    if k.as_u64() == Some(0x0102) {
                        found = Some(v.clone());
                    }
                }
            }
        }
        assert_eq!(found, Some(Value::U64(ENUM_UNKNOWN)));

        let bad = Value::Map(vec![(
            Value::Text("signals".into()),
            Value::Map(vec![(Value::U64(0xFFFF), Value::U64(1))]),
        )]);
        assert_eq!(t.subscribe(&bad), Err(E_INVALID));
    }

    #[test]
    fn out_of_table_rates_clamp_to_the_row_max() {
        let mut t = telem();
        let request = Value::Map(vec![(
            Value::Text("signals".into()),
            Value::Map(vec![
                // 0x0101 vehicle.state has max_hz 1.
                (Value::U64(0x0101), Value::U64(10)),
                // 0x0203 rpm has max_hz 10: 7 is kept as requested.
                (Value::U64(0x0203), Value::U64(7)),
            ]),
        )]);
        t.subscribe(&request).unwrap();
        assert_eq!(t.subscription().get(&0x0101), Some(&1), "clamped to max_hz");
        assert_eq!(
            t.subscription().get(&0x0203),
            Some(&7),
            "below max is unchanged"
        );
    }

    #[test]
    fn fragment_sized_messages_survive_the_wire() {
        use crate::mux::{Mux, FRAG_HEADER, TELEM_MIN_FRAGMENT};
        let mut t = telem();
        t.install_defaults();
        // Enough rows to force several messages at the smallest legal MTU.
        t.on_state_delta(
            StateKey::EngineEcu,
            &[
                ("rpm".to_string(), Val::Int(1200)),
                ("speed".to_string(), Val::Int(12)),
                ("corrected-speed".to_string(), Val::Int(13)),
                ("throttle".to_string(), Val::Text("on".to_string())),
                ("brake".to_string(), Val::Text("off".to_string())),
                ("power".to_string(), Val::Int(500)),
                ("temperature".to_string(), Val::Int(30)),
                ("kers".to_string(), Val::Text("on".to_string())),
                ("motor:voltage".to_string(), Val::Int(48_000)),
                ("motor:current".to_string(), Val::Int(1_200)),
            ],
        );
        t.on_state_delta(
            StateKey::Vehicle,
            &[("state".to_string(), Val::Text("parked-armed".to_string()))],
        );
        t.on_state_delta(
            StateKey::Battery0,
            &[
                ("state".to_string(), Val::Text("discharging".to_string())),
                ("charge".to_string(), Val::Text("77".to_string())),
                ("present".to_string(), Val::Text("true".to_string())),
                ("voltage".to_string(), Val::Text("48210".to_string())),
            ],
        );
        let payloads = t.tick(0, TELEM_MIN_FRAGMENT);
        assert!(!payloads.is_empty());
        let mut mux = Mux::new();
        mux.set_mtu(TELEM_MIN_FRAGMENT + 3);
        let mut near_boundary = false;
        for payload in &payloads {
            assert!(
                payload.len() + FRAG_HEADER <= usize::from(TELEM_MIN_FRAGMENT),
                "payload {} + header overflows max_fragment",
                payload.len()
            );
            assert!(mux.send_telem(payload), "the mux dropped a sized payload");
            near_boundary |= payload.len() + FRAG_HEADER + 16 > usize::from(TELEM_MIN_FRAGMENT);
        }
        assert!(near_boundary, "the test must reach the fragment boundary");
    }

    #[test]
    fn text_float_and_bool_adapt() {
        let t = telem();
        let hdop = t.registry().get(0x0708).unwrap();
        assert_eq!(
            adapt(hdop, &Val::Text("1.5".into())),
            Some(Value::Float(1.5))
        );
        let present = t.registry().get(0x0303).unwrap();
        assert_eq!(
            adapt(present, &Val::Text("true".into())),
            Some(Value::Bool(true))
        );
        let state = t.registry().get(0x0101).unwrap();
        assert_eq!(adapt(state, &Val::Int(7)), Some(Value::Text("7".into())));
    }
}
