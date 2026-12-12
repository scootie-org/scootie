//! The state-key handles and free-form wire names the alarm service reads and
//! writes, plus the [`Bus`] abstraction and [`LiveBus`] (a
//! [`scootie_bus::MirroredClient`]).
//!
//! ## State keys
//!
//! `alarm` — the service's own hash: `status`, `alarm-active`,
//! `trigger:source`, `trigger:timestamp`.
//!
//! `vehicle` — `state`, `seatbox:lock`, `handlebar:lock-sensor`,
//! `handlebar:position`.
//!
//! `settings` — the broker's settings capability: the `alarm.*` keys.
//!
//! `power-manager` — `state` (the hibernation-imminent states).
//!
//! `motion` — `wake-cause`, the durable one-shot hibernate wake stamp.

// ------------------------------------------------------------------ hash fields

pub const F_STATUS: &str = "status";
pub const F_ALARM_ACTIVE: &str = "alarm-active";
pub const F_TRIGGER_SOURCE: &str = "trigger:source";
pub const F_TRIGGER_TIMESTAMP: &str = "trigger:timestamp";

pub const F_VEHICLE_STATE: &str = "state";
pub const F_SEATBOX_LOCK: &str = "seatbox:lock";
pub const F_HANDLEBAR_LOCK: &str = "handlebar:lock-sensor";
pub const F_HANDLEBAR_POSITION: &str = "handlebar:position";

pub const F_PM_STATE: &str = "state";
pub const F_WAKE_CAUSE: &str = "wake-cause";

// ------------------------------------------------------------------- settings

pub const S_ENABLED: &str = "alarm.enabled";
pub const S_HONK: &str = "alarm.honk";
pub const S_DURATION: &str = "alarm.duration";
pub const S_SEATBOX_TRIGGER: &str = "alarm.seatbox-trigger";
pub const S_HAIRTRIGGER: &str = "alarm.hairtrigger";
pub const S_HAIRTRIGGER_DURATION: &str = "alarm.hairtrigger-duration";
pub const S_L1_COOLDOWN: &str = "alarm.l1-cooldown";
pub const S_TRIGGER_MOTION: &str = "alarm.trigger.motion";
pub const S_TRIGGER_HANDLEBAR: &str = "alarm.trigger.handlebar";

// ------------------------------------------------------------------- queues

/// The command queue the service consumes: `start:<s>`, `stop`, `disarm`,
/// `disable`.
pub const Q_ALARM: &str = "scooter:alarm";
/// The vehicle's horn command queue.
pub const Q_HORN: &str = "scooter:horn";
/// The vehicle's blinker command queue.
pub const Q_BLINKER: &str = "scooter:blinker";
/// The shared power-command queue; `hibernate-manual` requests re-hibernation.
pub const Q_POWER: &str = "scooter:power";

// ------------------------------------------------------------------- topics

/// `motion:interrupt` — the BMX055 engine envelope (`{type,engine,timestamp}`).
pub const T_INTERRUPT: &str = "motion:interrupt";
/// `vehicle` — the authorized `seatbox:opened` edge.
pub const T_VEHICLE: &str = "vehicle";

/// The topic payload that marks an authorized seatbox opening.
pub const MSG_SEATBOX_OPENED: &str = "seatbox:opened";

// ------------------------------------------------------------------- rpc

/// The motion-service suspend-gating RPC method.
pub const RPC_PREPARE_HIBERNATION: &str = "motion.prepare-hibernation";
/// The only profile `prepare-hibernation` accepts.
pub const PROFILE_ARMED_HIBERNATION: &str = "armed-hibernation";
/// Margin inside power-manager's hibernation-imminent delay.
pub const RPC_PREPARE_HIBERNATION_DEADLINE_MS: u64 = 1_500;

// ------------------------------------------------------------------- inhibitor

/// The bus **set** the service holds while it must not be suspended. The member
/// is the `who` string power-manager's blocker reconciliation keys on.
pub const SET_POWER_INHIBITS: &str = "power:inhibits";
pub const INHIBIT_ALARM: &str = "scootie-alarm";
/// Failed wake preparation blocks low power until a verified retry succeeds.
/// This is a safety invariant, not a user-configurable timeout.
pub const INHIBIT_ALARM_PROFILE: &str = "scootie-alarm-motion";
/// Retry cadence; expiry never grants permission to suspend.
pub const PREPARE_HIBERNATION_RETRY_MS: u64 = 5_000;

use std::time::Duration;

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::{Client, Notification};
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{BusError, DisconnectPolicy, MirroredClient, MirroredClientBuilder, StateMirror};

/// Every state key read by `scootie-alarm` and kept hot in memory by [`LiveBus`].
pub const WATCHED_STATE_KEYS: &[StateKey] = &[
    StateKey::Motion,
    StateKey::Vehicle,
    StateKey::Settings,
    StateKey::PowerManager,
];

/// Bus surface used by [`crate::Service`].
///
/// Tests and the scenario harness pass a raw [`Client`] directly; production
/// [`crate::applet_main`] passes [`LiveBus`], which serves watched state and
/// inhibitor reads from an in-memory [`StateMirror`].
pub trait Bus {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError>;
    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, BusError>;
    fn topic_subscribe(&mut self, topic: &str, from_seq: u64) -> Result<(), BusError>;
    fn next_notification(&mut self) -> Result<Notification, BusError>;
    fn queue_receive(&mut self, queue: &str, timeout_ms: u64) -> Result<Option<Vec<u8>>, BusError>;
    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError>;
    fn set_all(&mut self, name: &str) -> Result<Vec<String>, BusError>;
    fn set_add(&mut self, name: &str, member: &str) -> Result<bool, BusError>;
    fn set_remove(&mut self, name: &str, member: &str) -> Result<bool, BusError>;
    fn rpc_call(
        &mut self,
        method: &str,
        payload: &[u8],
        timeout_ms: u64,
    ) -> Result<Vec<u8>, BusError>;
}

impl Bus for Client {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError> {
        Client::state_get(self, key)
    }

    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, BusError> {
        Client::state_push(self, key, fields)
    }

    fn topic_subscribe(&mut self, topic: &str, from_seq: u64) -> Result<(), BusError> {
        Client::topic_subscribe(self, topic, from_seq)
    }

    fn next_notification(&mut self) -> Result<Notification, BusError> {
        Client::next_notification(self)
    }

    fn queue_receive(&mut self, queue: &str, timeout_ms: u64) -> Result<Option<Vec<u8>>, BusError> {
        Client::queue_receive(self, queue, timeout_ms)
    }

    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError> {
        Client::queue_send(self, queue, payload)
    }

    fn set_all(&mut self, name: &str) -> Result<Vec<String>, BusError> {
        Client::set_all(self, name)
    }

    fn set_add(&mut self, name: &str, member: &str) -> Result<bool, BusError> {
        Client::set_add(self, name, member)
    }

    fn set_remove(&mut self, name: &str, member: &str) -> Result<bool, BusError> {
        Client::set_remove(self, name, member)
    }

    fn rpc_call(
        &mut self,
        method: &str,
        payload: &[u8],
        timeout_ms: u64,
    ) -> Result<Vec<u8>, BusError> {
        Client::rpc_call(self, method, payload, timeout_ms)
    }
}

/// Production bus adapter for `scootie-alarm`: writes, queues, set mutations
/// and RPCs go through a [`Client`], while watched state keys (`Motion`,
/// `Vehicle`, `Settings`, `PowerManager`) and [`SET_POWER_INHIBITS`] are served
/// in memory from a push-based [`StateMirror`].
pub type LiveBus = MirroredClient;

/// Configure a [`MirroredClientBuilder`] for `scootie-alarm` watching all
/// [`WATCHED_STATE_KEYS`] and [`SET_POWER_INHIBITS`] with fail-closed reads
/// and own-write synchronization.
pub fn live_bus_builder() -> MirroredClientBuilder {
    let mut builder = StateMirror::builder();
    for &key in WATCHED_STATE_KEYS {
        builder = builder.state_all(key);
    }
    let spec = builder.set(SET_POWER_INHIBITS).build();
    MirroredClient::builder(spec)
        .disconnect_policy(DisconnectPolicy::FailClosed)
        .sync_own_writes(Duration::from_millis(20))
}

impl Bus for MirroredClient {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError> {
        MirroredClient::state_get(self, key)
    }

    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, BusError> {
        MirroredClient::state_push(self, key, fields)
    }

    fn topic_subscribe(&mut self, topic: &str, from_seq: u64) -> Result<(), BusError> {
        MirroredClient::topic_subscribe(self, topic, from_seq)
    }

    fn next_notification(&mut self) -> Result<Notification, BusError> {
        MirroredClient::next_notification(self)
    }

    fn queue_receive(&mut self, queue: &str, timeout_ms: u64) -> Result<Option<Vec<u8>>, BusError> {
        MirroredClient::queue_receive(self, queue, timeout_ms)
    }

    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError> {
        MirroredClient::queue_send(self, queue, payload)
    }

    fn set_all(&mut self, name: &str) -> Result<Vec<String>, BusError> {
        MirroredClient::set_all(self, name)
    }

    fn set_add(&mut self, name: &str, member: &str) -> Result<bool, BusError> {
        MirroredClient::set_add(self, name, member)
    }

    fn set_remove(&mut self, name: &str, member: &str) -> Result<bool, BusError> {
        MirroredClient::set_remove(self, name, member)
    }

    fn rpc_call(
        &mut self,
        method: &str,
        payload: &[u8],
        timeout_ms: u64,
    ) -> Result<Vec<u8>, BusError> {
        MirroredClient::rpc_call(self, method, payload, timeout_ms)
    }
}
