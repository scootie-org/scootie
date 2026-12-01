//! In-process trip counter folded into `scootie-vehicle`.
//!
//! Publishes the trip counter wire contracts on the bus:
//!
//! * `trip:counter` — the full projection ([`counter::Snapshot::fields`]),
//! * `trip` — the three bottom-bar numbers plus the counter status,
//! * `trip:ready` — `{value:1}` with a 90 s TTL,
//! * `trip:command-result` — the correlated `counter.reset` outcome,
//! * queue `scooter:trip` — reset requests from the Bluetooth bridge.
//!
//! Storage uses a coalescing worker, periodic checkpoints and durable
//! acknowledgements for resets, persisted in the broker's settings capability
//! via [`counter::BusStore`].

mod async_store;
pub mod command;
pub mod counter;

use std::collections::BTreeMap;
use std::path::PathBuf;

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;

use command::{
    bounded_error, expired_command_deadline, valid_command_deadline, ResetRequest, OP_COUNTER_RESET,
};
use counter::{Counter, MemoryStore, Snapshot, POLICY_BATTERY, POLICY_RIDE};

/// The command queue the Bluetooth bridge writes a reset request to.
pub const Q_TRIP: &str = "scooter:trip";
/// `publishers.ReadyTTL`: longer than the refresh interval, so a dead owner's
/// readiness lapses instead of staying true forever.
pub const READY_TTL_MS: u64 = 90_000;
/// The ticker interval: checkpoint the counter and refresh readiness.
pub const TICK_MS: i64 = 30_000;

pub const READY: StateKey = StateKey::TripReady;
pub const COUNTER: StateKey = StateKey::TripCounter;
pub const TRIP: StateKey = StateKey::Trip;
pub const COMMAND_RESULT: StateKey = StateKey::TripCommandResult;

/// The narrow bus slice the counter uses, so its unit tests can drive a
/// recording double instead of a broker.
pub trait Bus {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, String>;
    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, String>;
    fn state_expire(&mut self, key: StateKey, ttl_ms: u64) -> Result<(), String>;
    fn queue_receive(&mut self, queue: &str, deadline_ms: u64) -> Result<Option<Vec<u8>>, String>;
}

impl Bus for Client {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, String> {
        Client::state_get(self, key)
    }
    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, String> {
        Client::state_push(self, key, fields)
    }
    fn state_expire(&mut self, key: StateKey, ttl_ms: u64) -> Result<(), String> {
        Client::state_expire(self, key, ttl_ms)
    }
    fn queue_receive(&mut self, queue: &str, deadline_ms: u64) -> Result<Option<Vec<u8>>, String> {
        Client::queue_receive(self, queue, deadline_ms)
    }
}

const WATCH: &[(StateKey, &[&str])] = &[
    (StateKey::Battery0, &["present", "serial-number"]),
    (StateKey::Battery1, &["present", "serial-number"]),
    (StateKey::Vehicle, &["state"]),
    (StateKey::EngineEcu, &["odometer"]),
    (
        StateKey::Settings,
        &["trip.counter-reset", "scooter.dual-battery"],
    ),
];

pub struct Trip {
    counter: Counter,
    loading_store: Option<async_store::AsyncStore>,
    now_ms: i64,
    started: bool,
    seen: BTreeMap<String, String>,
    batteries: [Option<(bool, String)>; 2],
    dual_battery: bool,
    next_tick_ms: i64,
    pending_results: BTreeMap<String, counter::CommandResult>,
    watch_cursor: usize,
    start_phase: usize,
    start_hashes: Vec<Hash>,
}

impl Trip {
    /// Production uses an independent broker connection on a worker. Host
    /// scenarios may use an in-memory counter by omitting the socket.
    pub fn new(socket: Option<PathBuf>) -> Trip {
        Trip {
            counter: Counter::new_or_recover(Box::new(MemoryStore)),
            loading_store: socket.map(async_store::AsyncStore::new),
            now_ms: 0,
            started: false,
            seen: BTreeMap::new(),
            batteries: [None, None],
            dual_battery: false,
            next_tick_ms: i64::MAX,
            pending_results: BTreeMap::new(),
            watch_cursor: 0,
            start_phase: 0,
            start_hashes: Vec::new(),
        }
    }

    pub fn started(&self) -> bool {
        self.started
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn snapshot(&self) -> Snapshot {
        self.counter.snapshot()
    }

    /// Hydrate from the bus and start publishing (the trip service's
    /// `app.Run` startup order, minus the recorder).
    #[cfg(any(test, feature = "test-support"))]
    pub fn start(&mut self, now_ms: i64, bus: &mut dyn Bus) -> Result<(), String> {
        while !self.started {
            self.start_step(now_ms, bus)?;
            if self.loading_store.is_some() { break; }
        }
        Ok(())
    }

    /// Production startup resumes after each single bus exchange. A failed
    /// exchange retains its phase: never rehydrate or reread successful inputs
    /// merely because the vehicle's work budget expired before publishing.
    pub fn start_step(&mut self, now_ms: i64, bus: &mut dyn Bus) -> Result<(), String> {
        if self.started { return Ok(()); }
        if let Some(store) = &self.loading_store {
            if !store.loaded() { return Ok(()); }
            let store = self.loading_store.take().unwrap();
            self.counter = Counter::new(Box::new(store))?;
        }
        self.now_ms = now_ms;
        self.counter.set_clock(now_ms.div_euclid(1000));
        const KEYS: [StateKey; 5] = [StateKey::EngineEcu, StateKey::Settings,
            StateKey::Battery0, StateKey::Battery1, StateKey::Vehicle];
        match self.start_phase {
            0..=4 => self.start_hashes.push(bus.state_get(KEYS[self.start_phase])?),
            5 => {
                let hashes = std::mem::take(&mut self.start_hashes);
                for (key, hash) in KEYS.iter().zip(&hashes) {
                    if let Some((_, fields)) = WATCH.iter().find(|(watched, _)| watched == key) {
                        for field in *fields {
                            self.seen.insert(field_key(*key, field), text(hash, field));
                        }
                    }
                }
                self.hydrate_start(&hashes);
            }
            6 => { bus.state_push(COUNTER, &self.counter.snapshot().fields())?; }
            7 => self.publish_trip(bus, &self.counter.snapshot())?,
            8 => { bus.state_push(READY, &[("value".into(), Val::Int(1))])?; }
            9 => {
                bus.state_expire(READY, READY_TTL_MS)?;
                self.next_tick_ms = now_ms.saturating_add(TICK_MS);
                self.started = true;
                log::info!("trip counter ready (folded into vehicle)");
            }
            _ => unreachable!("completed startup is marked started"),
        }
        self.start_phase += 1;
        Ok(())
    }

    fn hydrate_start(&mut self, hashes: &[Hash]) {
        let engine = &hashes[0];
        let (odometer, known) = parse_odometer(engine);
        // Store errors must not stop the vehicle booting: the counter keeps
        // running in memory and the next save is retried.
        if let Err(e) = self.counter.hydrate(odometer, known) {
            log::warn!("trip: hydrate counter: {e}");
        }
        if known {
            if let Err(e) = self.counter.odometer(odometer) {
                log::warn!("trip: seed odometer: {e}");
            }
        }

        // Do not replace persisted policy with defaults while settings are
        // unavailable: startup resumes the same read on a later work slice.
        let settings = &hashes[1];
        self.dual_battery = parse_bool(&text(settings, "scooter.dual-battery"));
        for slot in 0..2 {
            let hash = &hashes[slot + 2];
            self.batteries[slot] = Some((
                parse_bool(&text(hash, "present")), text(hash, "serial-number")));
        }
        if let Err(e) = self.counter.configure_dual_battery(self.dual_battery) {
            log::warn!("trip: configure dual battery: {e}");
        }
        {
            match settings.get("trip.counter-reset") {
                Some(raw) => {
                    if let Err(e) = self.counter.policy(&raw.to_string()) {
                        log::warn!("trip: invalid counter reset policy: {e}");
                    }
                }
                None => {
                    if let Err(e) = self.counter.policy(POLICY_RIDE) {
                        log::warn!("trip: default counter policy: {e}");
                    }
                }
            }
        }
        for slot in 0..2 {
            if slot == 1 && !self.dual_battery {
                continue;
            }
            if let Some((present, serial)) = self.batteries[slot].clone() {
                if let Err(e) = self.counter.seed_battery(slot, present, &serial) {
                    log::warn!("trip: seed battery {slot}: {e}");
                }
            }
        }

        let state = text(&hashes[4], "state");
        if let Err(e) = self.counter.recover_vehicle_state(&state) {
            log::warn!("trip: recover vehicle state: {e}");
        }
    }

    /// Diff the watched hashes, then drain the command queue.
    #[cfg(any(test, feature = "test-support"))]
    pub fn pump(&mut self, bus: &mut dyn Bus) -> Result<(), String> {
        self.pump_watches(bus, WATCH)
    }

    pub fn pump_step(&mut self, bus: &mut dyn Bus) -> Result<(), String> {
        let cursor = self.watch_cursor;
        self.pump_watches(bus, &WATCH[cursor..cursor + 1])?;
        self.watch_cursor = (cursor + 1) % WATCH.len();
        Ok(())
    }

    fn pump_watches(&mut self, bus: &mut dyn Bus, watches: &[(StateKey, &[&str])]) -> Result<(), String> {
        if !self.started {
            return Ok(());
        }
        let mut dirty = false;
        for (key, fields) in watches {
            let hash = bus.state_get(*key)?;
            if matches!(key, StateKey::Battery0 | StateKey::Battery1) {
                let slot = usize::from(*key == StateKey::Battery1);
                let changed = fields.iter().any(|field| {
                    self.seen.get(&field_key(*key, field)) != Some(&text(&hash, field))
                });
                if !changed {
                    continue;
                }
                let present = parse_bool(&text(&hash, "present"));
                let serial = text(&hash, "serial-number");
                self.counter.battery(slot, present, &serial)?;
                self.batteries[slot] = Some((present, serial));
                for field in *fields {
                    self.seen.insert(field_key(*key, field), text(&hash, field));
                }
                dirty = true;
                continue;
            }
            for field in *fields {
                let value = text(&hash, field);
                if self.seen.get(&field_key(*key, field)) == Some(&value) {
                    continue;
                }
                {
                    let changed = self.apply(key, field, &value)?;
                    dirty |= changed;
                    self.seen.insert(field_key(*key, field), value);
                }
            }
        }
        if dirty {
            self.publish_counter(bus)?;
        }
        let ready: Vec<_> = self.pending_results.keys().filter(|id| self.counter.command_durable(id)).cloned().collect();
        for id in ready {
            if let Some(result) = self.pending_results.remove(&id) {
                self.publish_result(bus, &result.id, &result.op, &result.status, &result.error)?;
            }
        }
        self.drain_commands(bus)
    }

    fn apply(&mut self, key: &StateKey, field: &str, value: &str) -> Result<bool, String> {
        match (*key, field) {
            (StateKey::Vehicle, "state") => {
                self.counter
                    .vehicle_state_with_odometer(value, 0, false)?;
                Ok(true)
            }
            (StateKey::EngineEcu, "odometer") => match value.parse::<i64>() {
                Ok(odometer) if odometer >= 0 => {
                    self.counter.odometer(odometer)?;
                    Ok(true)
                }
                _ => Ok(false),
            },
            (StateKey::Settings, "trip.counter-reset") => match self.counter.policy(value) {
                Ok(()) => {
                    if value.eq_ignore_ascii_case(POLICY_BATTERY) {
                        self.seed_configured_batteries()?;
                    }
                    Ok(true)
                }
                Err(e) => {
                    log::warn!("trip: invalid counter reset policy: {e}");
                    Ok(false)
                }
            },
            (StateKey::Settings, "scooter.dual-battery") => {
                let enabled = parse_bool(value);
                self.dual_battery = enabled;
                self.counter.configure_dual_battery(enabled)?;
                if enabled {
                    if let Some((present, serial)) = self.batteries[1].clone() {
                        self.counter.seed_battery(1, present, &serial)?;
                    }
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn seed_configured_batteries(&mut self) -> Result<(), String> {
        if let Some((present, serial)) = self.batteries[0].clone() {
            self.counter.seed_battery(0, present, &serial)?;
        }
        if self.dual_battery {
            if let Some((present, serial)) = self.batteries[1].clone() {
                self.counter.seed_battery(1, present, &serial)?;
            }
        }
        Ok(())
    }

    fn drain_commands(&mut self, bus: &mut dyn Bus) -> Result<(), String> {
        if let Ok(Some(payload)) = bus.queue_receive(Q_TRIP, 1) {
            let raw = String::from_utf8_lossy(&payload).to_string();
            self.handle_command(&raw, bus)?;
        }
        Ok(())
    }

    /// Apply one `scooter:trip` request and publish its correlated result.
    pub fn handle_command(&mut self, raw: &str, bus: &mut dyn Bus) -> Result<(), String> {
        let request: ResetRequest = match serde_json::from_str(raw) {
            Ok(request) => request,
            Err(_) => {
                return self.publish_result(bus, "", OP_COUNTER_RESET, "error", "invalid");
            }
        };
        if request.op != OP_COUNTER_RESET {
            return self.publish_result(bus, &request.id, &request.op, "error", "invalid");
        }
        let now = self.now_ms;
        if expired_command_deadline(request.expires_at, now) {
            // A stale attempt stays silent so the retry's result is the only
            // one correlated with this id.
            return Ok(());
        }
        if !valid_command_deadline(request.expires_at, now) {
            return self.publish_result(bus, &request.id, &request.op, "error", "timeout");
        }
        match self.counter.manual_reset(&request.id) {
            Ok((snapshot, result)) => {
                // The snapshot precedes the result so a listener can never see a
                // generation it has not been told about.
                self.publish_snapshot(bus, &snapshot)?;
                if result.id.is_empty() || self.counter.command_durable(&result.id) {
                    self.publish_result(bus, &result.id, &result.op, &result.status, &result.error)
                } else if self.pending_results.len() < counter::COMMAND_LIMIT || self.pending_results.contains_key(&result.id) {
                    self.pending_results.insert(result.id.clone(), result);
                    Ok(())
                } else {
                    self.publish_result(bus, &request.id, &request.op, "error", "busy")
                }
            }
            Err(e) => {
                log::error!("trip: counter reset failed: {e}");
                self.publish_result(bus, &request.id, &request.op, "error", "internal")
            }
        }
    }

    /// The 30 s ticker: checkpoint and refresh readiness.
    pub fn advance_to(&mut self, now_ms: i64, bus: &mut dyn Bus) {
        self.now_ms = now_ms;
        self.counter.set_clock(now_ms.div_euclid(1000));
        if !self.started {
            return;
        }
        if now_ms >= self.next_tick_ms {
            if let Err(e) = self.counter.checkpoint() {
                log::warn!("trip: checkpoint: {e}");
            }
            let _ = self.publish_counter(bus);
            let _ = self.publish_ready(bus);
            self.next_tick_ms = now_ms.saturating_add(TICK_MS);
        }
    }

    /// Graceful stop: durable checkpoint, a final publish, and the explicit
    /// "not ready" a consumer checks (zero outlives the lapsed ready key).
    pub fn flush(&mut self) {
        if !self.counter.flush(std::time::Duration::from_secs(2)) {
            log::error!("trip checkpoint still pending after shutdown timeout");
        }
    }

    pub fn stop(&mut self, bus: &mut dyn Bus) {
        if !self.started {
            return;
        }
        if let Err(e) = self.counter.checkpoint() {
            log::warn!("trip: checkpoint: {e}");
        }
        let _ = self.publish_counter(bus);
        let _ = bus.state_push(READY, &[("value".to_string(), Val::Int(0))]);
        self.started = false;
        self.start_phase = 0;
        self.start_hashes.clear();
    }

    // ---------------------------------------------------------------- publishing

    fn publish_counter(&mut self, bus: &mut dyn Bus) -> Result<(), String> {
        let snapshot = self.counter.snapshot();
        self.publish_snapshot(bus, &snapshot)
    }

    fn publish_snapshot(&mut self, bus: &mut dyn Bus, snapshot: &Snapshot) -> Result<(), String> {
        // Both projections must reach Client's coalesced owned-state queue,
        // even when the first write consumes the work budget. The watcher has
        // already recorded this change and will not rediscover it next pass.
        let counter = bus.state_push(COUNTER, &snapshot.fields()).map(|_| ());
        let trip = self.publish_trip(bus, snapshot);
        counter.and(trip)
    }

    fn publish_trip(&self, bus: &mut dyn Bus, snapshot: &Snapshot) -> Result<(), String> {
        // The UI's bottom bar read the recorder's `trip` hash. Keep the same
        // key and field names, sourced from the counter (the recorder's
        // id/profile fields are intentionally gone with ride history).
        let text = |v: String| Val::Text(v);
        bus.state_push(
            TRIP,
            &[
                ("distance-m".to_string(), text(snapshot.distance_m.to_string())),
                ("duration-s".to_string(), text(snapshot.duration_s.to_string())),
                (
                    "average-speed-kmh".to_string(),
                    text(snapshot.average_speed_kmh.to_string()),
                ),
                ("status".to_string(), text(snapshot.status.clone())),
            ],
        )?;
        Ok(())
    }

    fn publish_result(
        &mut self,
        bus: &mut dyn Bus,
        id: &str,
        op: &str,
        status: &str,
        error: &str,
    ) -> Result<(), String> {
        bus.state_push(
            COMMAND_RESULT,
            &[
                ("id".to_string(), Val::Text(id.to_string())),
                ("op".to_string(), Val::Text(op.to_string())),
                ("status".to_string(), Val::Text(status.to_string())),
                ("error".to_string(), Val::Text(bounded_error(error))),
            ],
        )?;
        Ok(())
    }

    fn publish_ready(&mut self, bus: &mut dyn Bus) -> Result<(), String> {
        let ready = bus.state_push(READY, &[("value".to_string(), Val::Int(1))]).map(|_| ());
        let expiry = bus.state_expire(READY, READY_TTL_MS);
        ready.and(expiry)
    }


}

/// Watchers are per hash, so the diff baseline must be too.
fn field_key(key: StateKey, field: &str) -> String {
    format!("{key:?}.{field}")
}

fn parse_odometer(hash: &Hash) -> (i64, bool) {
    match hash
        .get("odometer")
        .map(|v| v.to_string())
        .and_then(|v| v.parse::<i64>().ok())
    {
        Some(odometer) if odometer >= 0 => (odometer, true),
        _ => (0, false),
    }
}

fn parse_bool(value: &str) -> bool {
    value == "1" || value.eq_ignore_ascii_case("true")
}

fn text(hash: &Hash, field: &str) -> String {
    hash.get(field).map(|v| v.to_string()).unwrap_or_default()
}
