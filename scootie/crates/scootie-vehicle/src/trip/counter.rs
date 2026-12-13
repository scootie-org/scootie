//! The persistent vehicle-wide trip counter (`trip:counter`).
//!
//! Distance is odometer accrual while Ready-to-Drive is active, duration is the
//! Ready-to-Drive interval, and the average is derived from both. Every
//! mutation updates a coalesced checkpoint; production persists on a worker
//! every 30 seconds and promptly at ride end/reset. The broker owns the durable
//! checkpoint in its persistent settings store; this service owns no state file.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use scootie_bus::broker::Val;
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::BusError;
use serde::{Deserialize, Serialize};

/// Typed error for trip counter persistence, validation, and bus operations.
#[derive(Debug)]
pub enum TripError {
    Bus(BusError),
    Io(std::io::Error),
    Json(serde_json::Error),
    CheckpointNotText,
    UnsupportedCheckpointVersion(u32),
    StillLoading,
    InvalidPolicy(String),
    InvalidBatterySlot(usize),
    Store(String),
}

impl fmt::Display for TripError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bus(err) => err.fmt(f),
            Self::Io(err) => err.fmt(f),
            Self::Json(err) => write!(f, "trip checkpoint json: {err}"),
            Self::CheckpointNotText => f.write_str("trip checkpoint is not text"),
            Self::UnsupportedCheckpointVersion(v) => {
                write!(f, "unsupported trip checkpoint version {v}")
            }
            Self::StillLoading => f.write_str("trip checkpoint still loading"),
            Self::InvalidPolicy(value) => write!(f, "invalid counter reset policy {value:?}"),
            Self::InvalidBatterySlot(slot) => write!(f, "invalid battery slot {slot}"),
            Self::Store(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for TripError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Bus(err) => Some(err),
            Self::Io(err) => Some(err),
            Self::Json(err) => Some(err),
            _ => None,
        }
    }
}

impl From<BusError> for TripError {
    fn from(err: BusError) -> Self {
        Self::Bus(err)
    }
}

impl From<std::io::Error> for TripError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<serde_json::Error> for TripError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

pub const POLICY_RIDE: &str = "ride";
pub const POLICY_DAY: &str = "day";
pub const POLICY_BATTERY: &str = "battery";
pub const POLICY_MANUAL: &str = "manual";

/// Bounded retry deduplication: one day and at most 128 resets. This is not
/// a historical command archive.
pub const COMMAND_RETENTION_S: i64 = 24 * 3600;
pub const COMMAND_LIMIT: usize = 128;

/// A time before this is boot-time noise, not a wall clock: day anchors and
/// durations are not derived from it.
pub const TRUSTWORTHY_SINCE: i64 = 1_577_836_800;

/// The projected counter, as `trip:counter` publishes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub distance_m: i64,
    pub duration_s: i64,
    pub average_speed_kmh: i64,
    pub reset_policy: String,
    pub reset_at: i64,
    pub reset_reason: String,
    pub generation: i64,
    pub status: String,
    pub updated_at: i64,
}

impl Snapshot {
    /// The `trip:counter` hash. Every value is encoded as text so clients
    /// comparing string fields see consistent values.
    pub fn fields(&self) -> Vec<(String, Val)> {
        let text = |v: i64| Val::Text(v.to_string());
        vec![
            ("api-version".to_string(), Val::Text("1".to_string())),
            ("distance-m".to_string(), text(self.distance_m)),
            ("duration-s".to_string(), text(self.duration_s)),
            (
                "average-speed-kmh".to_string(),
                text(self.average_speed_kmh),
            ),
            (
                "reset-policy".to_string(),
                Val::Text(self.reset_policy.clone()),
            ),
            ("reset-at".to_string(), text(self.reset_at)),
            (
                "reset-reason".to_string(),
                Val::Text(self.reset_reason.clone()),
            ),
            ("generation".to_string(), text(self.generation)),
            ("status".to_string(), Val::Text(self.status.clone())),
            ("updated-at".to_string(), text(self.updated_at)),
        ]
    }
}

/// One recorded command outcome: the durable idempotency record.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredCommand {
    pub status: String,
    pub error: String,
    pub created_at: i64,
}

/// Durable trip counter state persisted across restarts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CounterState {
    pub distance_m: i64,
    pub duration_s: i64,
    pub reset_policy: String,
    pub reset_at: i64,
    pub reset_reason: String,
    pub generation: i64,
    pub updated_at: i64,
    pub active: bool,
    pub ready_started_at: i64,
    pub last_odometer: Option<i64>,
    pub session_open: bool,
    pub battery_serial: [String; 2],
    pub daily_anchor: String,
    pub dual_battery: bool,
    /// Recorded command outcomes by id.
    pub commands: BTreeMap<String, StoredCommand>,
}

impl CounterState {
    fn initial(now: i64, odometer: Option<i64>) -> CounterState {
        CounterState {
            reset_policy: POLICY_RIDE.to_string(),
            reset_reason: "initial".to_string(),
            reset_at: now,
            updated_at: now,
            last_odometer: odometer,
            ..CounterState::default()
        }
    }
}

/// The outcome of one command, correlated by id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandResult {
    pub id: String,
    pub op: String,
    pub status: String,
    pub error: String,
}

/// The persistence the counter talks to. Production wraps `BusStore` in
/// the coalescing worker; tests can exercise synchronous or failing stores.
pub trait Store {
    fn load(&mut self) -> Result<Option<CounterState>, TripError>;
    fn save(&mut self, state: &CounterState) -> Result<(), TripError>;
    fn command_durable(&self, _id: &str) -> bool {
        true
    }
    fn flush(&mut self, _timeout: std::time::Duration) -> bool {
        true
    }
}

pub const CHECKPOINT_KEY: &str = "internal.trip-counter";
const CHECKPOINT_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct Checkpoint {
    version: u32,
    counter: CounterState,
}

/// One atomic checkpoint in the broker's persistent settings. Only the
/// background worker uses this connection; the vehicle loop never waits on it.
pub struct BusStore {
    socket: PathBuf,
    client: Option<Client>,
}

impl BusStore {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
            client: None,
        }
    }

    fn client(&mut self) -> Result<&mut Client, TripError> {
        if let Some(ref mut client) = self.client {
            return Ok(client);
        }
        let mut client = Client::connect(&self.socket)?;
        // Durable checkpoint writes may include fsync; they have their own
        // worker and must not inherit the hardware loop's short deadline.
        client.set_io_timeout(std::time::Duration::from_secs(2));
        Ok(self.client.insert(client))
    }
}

/// A no-persistence store for host tests and harness scenarios: the counter
/// still works and publishes, it just starts empty on every process.
#[derive(Default)]
pub struct MemoryStore;

impl Store for MemoryStore {
    fn load(&mut self) -> Result<Option<CounterState>, TripError> {
        Ok(None)
    }
    fn save(&mut self, _state: &CounterState) -> Result<(), TripError> {
        Ok(())
    }
}

impl Store for BusStore {
    fn load(&mut self) -> Result<Option<CounterState>, TripError> {
        let settings = self.client()?.state_get(StateKey::Settings)?;
        let text = match settings.get(CHECKPOINT_KEY) {
            None => return Ok(None),
            Some(Val::Text(text)) if text.is_empty() => return Ok(None),
            Some(Val::Text(text)) => text,
            Some(_) => return Err(TripError::CheckpointNotText),
        };
        let checkpoint: Checkpoint = serde_json::from_str(text)?;
        if checkpoint.version != CHECKPOINT_VERSION {
            return Err(TripError::UnsupportedCheckpointVersion(checkpoint.version));
        }
        Ok(Some(checkpoint.counter))
    }

    fn save(&mut self, state: &CounterState) -> Result<(), TripError> {
        let text = serde_json::to_string(&Checkpoint {
            version: CHECKPOINT_VERSION,
            counter: state.clone(),
        })?;
        // The broker acknowledges this internal setting only after committing
        // its persistent store. Reset success must never precede that ACK.
        self.client()?.state_push(
            StateKey::Settings,
            &[(CHECKPOINT_KEY.into(), Val::Text(text))],
        )?;
        Ok(())
    }
}

pub struct Counter {
    state: CounterState,
    store: Box<dyn Store>,
    now: i64,
    hydrated: bool,
}

impl Counter {
    pub fn command_durable(&self, id: &str) -> bool {
        self.store.command_durable(id)
    }
    pub fn flush(&mut self, timeout: std::time::Duration) -> bool {
        self.store.flush(timeout)
    }
    /// Load the durable state. `hydrate` creates it when the store had none.
    pub fn new(store: Box<dyn Store>) -> Result<Counter, TripError> {
        let mut store = store;
        let (state, hydrated) = match store.load()? {
            Some(state) => (state, true),
            None => (CounterState::default(), false),
        };
        Ok(Counter {
            state,
            store,
            now: 0,
            hydrated,
        })
    }

    /// Like [`Counter::new`], but a corrupt/unreadable store starts from the
    /// empty state. Production waits for broker hydration on the worker instead
    /// of replacing a checkpoint after a transient connection failure.
    pub fn new_or_recover(mut store: Box<dyn Store>) -> Counter {
        let (state, hydrated) = match store.load() {
            Ok(Some(state)) => (state, true),
            Ok(None) => (CounterState::default(), false),
            Err(e) => {
                log::warn!("trip counter: cannot load state ({e}); starting empty");
                (CounterState::default(), false)
            }
        };
        Counter {
            state,
            store,
            now: 0,
            hydrated,
        }
    }

    /// The service clock, in Unix seconds.
    pub fn set_clock(&mut self, now: i64) {
        self.now = now;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn state(&self) -> &CounterState {
        &self.state
    }

    /// Initialize the counter state on first use when no checkpoint exists.
    pub fn hydrate(&mut self, odometer: i64, valid: bool) -> Result<(), TripError> {
        if self.hydrated {
            return Ok(());
        }
        self.state = CounterState::initial(self.now, valid.then_some(odometer));
        self.hydrated = true;
        self.save()
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snapshot_locked(self.now)
    }

    fn save_if_changed(&mut self, before: &CounterState) -> Result<bool, TripError> {
        if self.state == *before {
            return Ok(false);
        }
        self.state.updated_at = self.now;
        self.save()?;
        Ok(true)
    }

    pub fn policy(&mut self, value: &str) -> Result<(), TripError> {
        let next =
            parse_policy(value).ok_or_else(|| TripError::InvalidPolicy(value.to_string()))?;
        self.ensure();
        let before = self.state.clone();
        if self.state.reset_policy != next {
            self.state.reset_policy = next.to_string();
            if next == POLICY_DAY && trustworthy(self.now) {
                self.state.daily_anchor = local_date(self.now);
            }
        }
        let _ = self.save_if_changed(&before)?;
        Ok(())
    }

    pub fn configure_dual_battery(&mut self, enabled: bool) -> Result<(), TripError> {
        self.ensure();
        let before = self.state.clone();
        self.state.dual_battery = enabled;
        let _ = self.save_if_changed(&before)?;
        Ok(())
    }

    /// Record an identity without treating it as a replacement.
    pub fn seed_battery(
        &mut self,
        slot: usize,
        present: bool,
        serial: &str,
    ) -> Result<(), TripError> {
        self.battery_with(slot, present, serial, true)
    }

    pub fn battery(&mut self, slot: usize, present: bool, serial: &str) -> Result<(), TripError> {
        self.battery_with(slot, present, serial, false)
    }

    fn battery_with(
        &mut self,
        slot: usize,
        present: bool,
        serial: &str,
        seed: bool,
    ) -> Result<(), TripError> {
        if slot > 1 {
            return Err(TripError::InvalidBatterySlot(slot));
        }
        self.ensure();
        if slot == 1 && !self.state.dual_battery {
            return Ok(());
        }
        let before = self.state.clone();
        let serial = serial.trim();
        let old = self.state.battery_serial[slot].clone();
        if present && !serial.is_empty() {
            if !seed
                && !old.is_empty()
                && old != serial
                && self.state.reset_policy == POLICY_BATTERY
            {
                self.reset_locked(self.now, "battery");
            }
            self.state.battery_serial[slot] = serial.to_string();
        }
        let _ = self.save_if_changed(&before)?;
        Ok(())
    }

    pub fn odometer(&mut self, odometer: i64) -> Result<(), TripError> {
        if odometer < 0 {
            return Ok(());
        }
        self.ensure();
        let before = self.state.clone();
        self.observe_odometer(odometer);
        if self.state.active && self.state.ready_started_at == 0 && trustworthy(self.now) {
            self.state.ready_started_at = self.now;
        }
        let _ = self.save_if_changed(&before)?;
        Ok(())
    }

    fn observe_odometer(&mut self, odometer: i64) {
        if self.state.active {
            if let Some(last) = self.state.last_odometer {
                if odometer >= last {
                    self.state.distance_m += odometer - last;
                }
            }
        }
        // A rollback rebases the odometer without subtracting accrued distance.
        self.state.last_odometer = Some(odometer);
    }

    /// Discard the unobserved interval since the last durable checkpoint while
    /// applying the startup vehicle snapshot.
    pub fn recover_vehicle_state(&mut self, state: &str) -> Result<(), TripError> {
        self.ensure();
        let before = self.state.clone();
        if self.state.active {
            self.state.ready_started_at = 0;
        }
        if state == "ready-to-drive" {
            if !self.state.active {
                self.start_ready(self.now);
            } else if trustworthy(self.now) {
                self.state.ready_started_at = self.now;
            }
        } else {
            self.state.active = false;
            self.state.ready_started_at = 0;
            if !paused_ride_state(state) {
                self.state.session_open = false;
            }
        }
        let _ = self.save_if_changed(&before)?;
        Ok(())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn vehicle_state(&mut self, state: &str) -> Result<(), TripError> {
        self.vehicle_state_with_odometer(state, 0, false)
    }

    /// Account for the terminal odometer snapshot before ending an active
    /// Ready-to-Drive interval.
    pub fn vehicle_state_with_odometer(
        &mut self,
        state: &str,
        odometer: i64,
        valid: bool,
    ) -> Result<(), TripError> {
        self.ensure();
        let before = self.state.clone();
        if state == "ready-to-drive" {
            if !self.state.active {
                self.start_ready(self.now);
            }
        } else {
            if valid && odometer >= 0 {
                self.observe_odometer(odometer);
            }
            self.checkpoint_duration();
            if !paused_ride_state(state) {
                self.state.session_open = false;
            }
        }
        let _ = self.save_if_changed(&before)?;
        Ok(())
    }

    fn start_ready(&mut self, now: i64) {
        if !self.state.session_open {
            if self.should_reset_ride(now) {
                let reason = self.state.reset_policy.clone();
                self.reset_locked(now, &reason);
            }
            self.state.session_open = true;
        }
        self.state.active = true;
        if trustworthy(now) {
            self.state.ready_started_at = now;
        }
    }

    /// Make elapsed Ready-to-Drive time durable without ending it.
    pub fn checkpoint(&mut self) -> Result<bool, TripError> {
        self.ensure();
        if !self.state.active {
            return Ok(false);
        }
        let before = self.state.clone();
        self.accrue_duration(self.now);
        if trustworthy(self.now) {
            self.state.ready_started_at = self.now;
        }
        self.save_if_changed(&before)
    }

    /// Apply a manual reset, recording the id so a retry cannot reset twice.
    pub fn manual_reset(&mut self, id: &str) -> Result<(Snapshot, CommandResult), TripError> {
        self.ensure();
        let id = id.trim();
        let now = self.now;
        if id.is_empty() {
            return Ok((
                self.snapshot_locked(now),
                CommandResult {
                    id: String::new(),
                    op: "counter.reset".to_string(),
                    status: "error".to_string(),
                    error: "invalid".to_string(),
                },
            ));
        }
        if let Some(recorded) = self.state.commands.get(id) {
            let result = CommandResult {
                id: id.to_string(),
                op: "counter.reset".to_string(),
                status: recorded.status.clone(),
                error: recorded.error.clone(),
            };
            return Ok((self.snapshot_locked(now), result));
        }

        let mut result = CommandResult {
            id: id.to_string(),
            op: "counter.reset".to_string(),
            status: String::new(),
            error: String::new(),
        };
        if self.state.active {
            result.status = "error".to_string();
            result.error = "busy".to_string();
        } else {
            let odometer = self.state.last_odometer;
            self.counter_reset(now, odometer, "manual");
            result.status = "ok".to_string();
        }
        self.state.commands.insert(
            id.to_string(),
            StoredCommand {
                status: result.status.clone(),
                error: result.error.clone(),
                created_at: now,
            },
        );
        self.prune_commands(id, now);
        self.save()?;
        Ok((self.snapshot_locked(now), result))
    }

    fn counter_reset(&mut self, now: i64, odometer: Option<i64>, reason: &str) {
        self.state.distance_m = 0;
        self.state.duration_s = 0;
        self.state.reset_at = now;
        self.state.reset_reason = reason.to_string();
        self.state.generation += 1;
        self.state.updated_at = now;
        if let Some(odometer) = odometer {
            self.state.last_odometer = Some(odometer);
        }
    }

    fn prune_commands(&mut self, keep: &str, now: i64) {
        let cutoff = now - COMMAND_RETENTION_S;
        self.state
            .commands
            .retain(|id, command| id == keep || command.created_at >= cutoff);
        if self.state.commands.len() > COMMAND_LIMIT {
            // Keep the newest `COMMAND_LIMIT` plus the command being recorded,
            // so a stalled clock cannot evict the result being written.
            let mut order: Vec<(i64, String)> = self
                .state
                .commands
                .iter()
                .map(|(id, command)| (command.created_at, id.clone()))
                .collect();
            order.sort_by(|a, b| b.cmp(a));
            let doomed: Vec<String> = order
                .into_iter()
                .skip(COMMAND_LIMIT)
                .map(|(_, id)| id)
                .filter(|id| id != keep)
                .collect();
            for id in doomed {
                self.state.commands.remove(&id);
            }
        }
    }

    fn should_reset_ride(&mut self, now: i64) -> bool {
        match self.state.reset_policy.as_str() {
            POLICY_RIDE => true,
            POLICY_DAY => {
                if !trustworthy(now) {
                    return false;
                }
                let today = local_date(now);
                if self.state.daily_anchor.is_empty() {
                    self.state.daily_anchor = today;
                    return false;
                }
                today > self.state.daily_anchor
            }
            _ => false,
        }
    }

    fn reset_locked(&mut self, now: i64, reason: &str) {
        let was_active = self.state.active;
        self.checkpoint_duration();
        self.state.distance_m = 0;
        self.state.duration_s = 0;
        self.state.reset_at = now;
        self.state.reset_reason = reason.to_string();
        self.state.generation += 1;
        if self.state.reset_policy == POLICY_DAY && trustworthy(now) {
            self.state.daily_anchor = local_date(now);
        }
        if was_active {
            self.state.active = true;
            if trustworthy(now) {
                self.state.ready_started_at = now;
            }
        }
    }

    fn accrue_duration(&mut self, now: i64) {
        if self.state.active && self.state.ready_started_at > 0 && now > self.state.ready_started_at
        {
            self.state.duration_s += now - self.state.ready_started_at;
        }
    }

    fn checkpoint_duration(&mut self) {
        self.accrue_duration(self.now);
        self.state.active = false;
        self.state.ready_started_at = 0;
    }

    fn snapshot_locked(&self, now: i64) -> Snapshot {
        let mut duration = self.state.duration_s;
        if self.state.active && self.state.ready_started_at > 0 && now > self.state.ready_started_at
        {
            duration += now - self.state.ready_started_at;
        }
        let mut average = 0;
        if duration > 0 {
            average = (self.state.distance_m * 36 + duration * 5) / (duration * 10);
        }
        Snapshot {
            distance_m: self.state.distance_m,
            duration_s: duration,
            average_speed_kmh: average,
            reset_policy: self.state.reset_policy.clone(),
            reset_at: self.state.reset_at,
            reset_reason: self.state.reset_reason.clone(),
            generation: self.state.generation,
            status: if self.state.active {
                "recording"
            } else {
                "idle"
            }
            .to_string(),
            updated_at: self.state.updated_at,
        }
    }

    fn ensure(&self) {
        assert!(self.hydrated, "counter used before hydrate");
    }

    fn save(&mut self) -> Result<(), TripError> {
        self.store.save(&self.state)
    }
}

fn parse_policy(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        POLICY_RIDE => Some(POLICY_RIDE),
        POLICY_DAY => Some(POLICY_DAY),
        POLICY_BATTERY => Some(POLICY_BATTERY),
        POLICY_MANUAL => Some(POLICY_MANUAL),
        _ => None,
    }
}

fn paused_ride_state(state: &str) -> bool {
    matches!(state, "parked" | "hop-on" | "hop-on-learning")
}

fn trustworthy(v: i64) -> bool {
    v >= TRUSTWORTHY_SINCE
}

/// Format a Unix timestamp as a local calendar date (`YYYY-MM-DD`).
fn local_date(v: i64) -> String {
    match chrono::DateTime::from_timestamp(v, 0) {
        Some(utc) => utc
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d")
            .to_string(),
        None => String::new(),
    }
}
