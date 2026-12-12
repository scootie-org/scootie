//! The state-key handles, wire names and field names the power manager reads
//! and writes, plus the [`Bus`] abstraction and [`LiveBus`] (backed by a
//! push-based [`scootie_bus::StateMirror`]).
//!
//! ## State keys
//!
//! `power-manager` — the service's own hash: `state`, `wakeup-source`,
//! `wake-timer-seconds`, `hibernate-request-id`/`hibernate-status`/
//! `hibernate-error`.
//!
//! `power-manager:busy-services` — the inhibitor snapshot, replaced on every
//! change. **One format**: the hash field name is the `power:inhibits` set
//! member verbatim (`who[:type]`, no suffix = block) and the value is the
//! type. Producers read back the same member string they wrote as their
//! acknowledgement.
//!
//! `vehicle` — `state`.
//!
//! Main battery slot 0 (`state`/`present`/`charge`).
//!
//! Main battery slot 1.
//!
//! `cb-battery` (`present`/`charge`) — reserve input for last-ditch hibernate.
//!
//! `aux-battery` (`voltage`) — 12 V rail input for last-ditch hibernate.
//!
//! `settings` — the broker's settings capability (`pm.*`).
//!
//! `system` — `cpu:governor`.
//!
//! `gps` — time-sync evidence input. Reads `synced-at` (written after a
//! successful `chronyc settime`) and falls back to `active` (set by
//! `scootie-modem` only after a confirmed `settime`).
//!
//! `remote-access` — the cloud bridge state that keeps a battery-less scooter
//! awake when `pm.suspend-when-online=false`.

/// The bus **set** of free-form suspend inhibitors. A member is the
/// inhibitor's `who`; an optional `:<type>` suffix specifies the type
/// (`block` default, `delay`, `suspend-only`). The modem holds the plain member
/// `scootie-modem`.
pub const SET_POWER_INHIBITS: &str = "power:inhibits";
/// The modem's inhibitor marker in [`SET_POWER_INHIBITS`].
pub const INHIBIT_MODEM: &str = "scootie-modem";

/// `scooter:power` — the power command queue (`suspend`, `hibernate`,
/// `hibernate-manual`, `hibernate-for:<s>`, `hibernate-cancel`, `reboot`, `run`).
pub const Q_POWER: &str = "scooter:power";
/// `scooter:governor` — the CPU governor command queue.
pub const Q_GOVERNOR: &str = "scooter:governor";
/// `scooter:state` — where an explicit hibernate writes its vehicle-preparation
/// request.
pub const Q_SCOOTER_STATE: &str = "scooter:state";
/// `scooter:modem` — the modem command queue; pm pushes `disable`/`enable`.
pub const Q_MODEM: &str = "scooter:modem";

// Hash fields.
pub const F_STATE: &str = "state";
pub const F_PRESENT: &str = "present";
pub const F_POWER_CONFIRMED_OFF: &str = "power-confirmed-off";
pub const F_CHARGE: &str = "charge";
pub const F_VOLTAGE: &str = "voltage";
pub const F_ACTIVE: &str = "active";
pub const F_WAKEUP_SOURCE: &str = "wakeup-source";
pub const F_WAKEUP_SEQ: &str = "wakeup-seq";
pub const F_WAKE_TIMER_SECONDS: &str = "wake-timer-seconds";
pub const F_WAKE_TIMER_ACK_SECONDS: &str = "wake-timer-ack-seconds";
pub const F_WAKE_TIMER_ARMED: &str = "wake-timer-armed";
pub const F_POWER_STATE_SENT: &str = "power-state-sent";
pub const F_HIBERNATE_REQUEST_ID: &str = "hibernate-request-id";
pub const F_HIBERNATE_STATUS: &str = "hibernate-status";
pub const F_HIBERNATE_ERROR: &str = "hibernate-error";
pub const F_CPU_GOVERNOR: &str = "cpu:governor";
/// `gps:synced-at` — non-empty once a GPS clock set was confirmed. The
/// current board producer publishes `gps.active` instead (set only after a
/// successful `chronyc settime`), so PM reads `synced-at` first and falls back
/// to `active == true`; a mere fix sets neither field.
pub const F_SYNCED_AT: &str = "synced-at";
/// `clock:source` — `"gps"`, `"ble"`, `"nrf-rtc"`, or `"ntp"` once a trusted
/// clock source has confirmed the system wall clock.
pub const F_SOURCE: &str = "source";

// Settings keys (`settings.capnp`, owner pm-service).
pub const S_HIBERNATION_TIMER: &str = "pm.hibernation-timer";
pub const S_DEFAULT_STATE: &str = "pm.default-state";
pub const S_SUSPEND_WHEN_ONLINE: &str = "pm.suspend-when-online";
pub const S_LAST_DITCH_ENABLED: &str = "pm.last-ditch-hibernate-enabled";
pub const S_WAKE_TIMER_MAX_SECONDS: &str = "pm.wake-timer-max-seconds";
pub const S_WAKE_TIMER_ACK_TIMEOUT: &str = "pm.wake-timer-ack-timeout";
pub const S_SCHEDULED_ENABLED: &str = "pm.scheduled-hibernate-enabled";
pub const S_SCHEDULED_CRON: &str = "pm.scheduled-hibernate-cron";
pub const S_SCHEDULED_DURATION: &str = "pm.scheduled-hibernate-duration";

/// Vehicle states that permit a low-power transition: only `stand-by` —
/// `reboot` additionally allows `shutting-down`.
pub const VEHICLE_STANDBY: &str = "stand-by";
pub const VEHICLE_PARKED: &str = "parked";
pub const VEHICLE_SHUTTING_DOWN: &str = "shutting-down";
pub const VEHICLE_READY: &str = "ready-to-drive";

/// The RTC/nRF52 wake line; a wake on this IRQ skips the pre-suspend delay.
pub const RTC_WAKEUP_IRQ: &str = "45";
/// The kernel `/proc/interrupts` file and RTC handler name for dynamic virq lookup.
pub const PROC_INTERRUPTS: &str = "/proc/interrupts";
pub const RTC_IRQ_NAME: &str = "snvs-rtc-lp";

/// Kernel wakeup IRQ sysfs file.
pub const SYS_PM_WAKEUP_IRQ: &str = "/sys/power/pm_wakeup_irq";
/// `/sys/class/rtc/rtc0/wakealarm` — epoch-second RTC wakeup timer for RAM suspend.
pub const SYS_RTC_WAKEALARM: &str = "/sys/class/rtc/rtc0/wakealarm";
/// CPU frequency scaling governor sysfs path.
pub const SYS_CPU_GOVERNOR: &str = "/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor";
/// The tty wakeup lines enabled at startup.
pub const WAKEUP_SOURCES: &[&str] = &["ttymxc0", "ttymxc1"];
/// `/data/pm-scheduled-hibernate` — the "last shutdown was a scheduled
/// hibernation" flag (uptime-based cooldown input).
pub const SCHEDULED_MARKER: &str = "/data/pm-scheduled-hibernate";

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use scootie_bus::broker::{Hash, Val};
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{BusError, StateMirror};

/// Every state key read by `scootie-pm` and kept hot in memory by [`LiveBus`].
pub const WATCHED_STATE_KEYS: &[StateKey] = &[
    StateKey::Vehicle,
    StateKey::Battery0,
    StateKey::Battery1,
    StateKey::CbBattery,
    StateKey::AuxBattery,
    StateKey::RemoteAccess,
    StateKey::PowerManager,
    StateKey::PowerManagerBusy,
    StateKey::Settings,
    StateKey::Gps,
    StateKey::Clock,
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
    fn set_all(&mut self, name: &str) -> Result<Vec<String>, BusError>;
    fn queue_receive(&mut self, queue: &str, timeout_ms: u64) -> Result<Option<Vec<u8>>, BusError>;
    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError>;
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

    fn set_all(&mut self, name: &str) -> Result<Vec<String>, BusError> {
        Client::set_all(self, name)
    }

    fn queue_receive(&mut self, queue: &str, timeout_ms: u64) -> Result<Option<Vec<u8>>, BusError> {
        Client::queue_receive(self, queue, timeout_ms)
    }

    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError> {
        Client::queue_send(self, queue, payload)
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

/// Production bus adapter for `scootie-pm`: writes, queues and RPCs go through
/// a [`Client`], while watched state keys and [`SET_POWER_INHIBITS`] are served
/// in memory from a push-based [`StateMirror`].
pub struct LiveBus {
    client: Client,
    mirror: StateMirror,
    mirror_stop: Arc<AtomicBool>,
}

impl LiveBus {
    /// Connect to the broker at `socket`, start the push-based [`StateMirror`]
    /// for all [`WATCHED_STATE_KEYS`] and [`SET_POWER_INHIBITS`], and wait
    /// briefly for the initial snapshot seed.
    pub fn connect(socket: impl AsRef<Path>) -> Result<Self, BusError> {
        let socket = socket.as_ref();
        let client = Client::connect(socket).map_err(BusError::from_io)?;
        let mirror_stop = Arc::new(AtomicBool::new(false));
        let mut builder = StateMirror::builder();
        for &key in WATCHED_STATE_KEYS {
            builder = builder.state_all(key);
        }
        builder = builder.set(SET_POWER_INHIBITS);
        let mirror = builder.start(socket, Arc::clone(&mirror_stop));
        wait_for_seed(&mirror, Duration::from_secs(2));
        Ok(Self {
            client,
            mirror,
            mirror_stop,
        })
    }

    pub fn mirror(&self) -> &StateMirror {
        &self.mirror
    }

    pub fn generation(&self) -> u64 {
        self.mirror.generation()
    }

    pub fn wait_change(&self, since_gen: u64, timeout: Duration) -> u64 {
        self.mirror.wait_change(since_gen, timeout)
    }

    pub fn stop(&self) {
        self.mirror_stop.store(true, Ordering::SeqCst);
        self.mirror.stop();
    }
}

impl Bus for LiveBus {
    fn state_get(&mut self, key: StateKey) -> Result<Hash, BusError> {
        if WATCHED_STATE_KEYS.contains(&key) {
            if !self.mirror.is_connected() {
                return Err(BusError::Disconnected(
                    "state mirror not connected".to_string(),
                ));
            }
            let hash = self
                .mirror
                .get_state(key)
                .into_iter()
                .map(|(k, v)| (k, Val::Text(v)))
                .collect();
            return Ok(hash);
        }
        self.client.state_get(key)
    }

    fn state_push(
        &mut self,
        key: StateKey,
        fields: &[(String, Val)],
    ) -> Result<Vec<String>, BusError> {
        let before = self.mirror.generation();
        let changed = self.client.state_push(key, fields)?;
        if !changed.is_empty() && WATCHED_STATE_KEYS.contains(&key) && self.mirror.is_connected() {
            self.mirror.wait_change(before, Duration::from_millis(20));
        }
        Ok(changed)
    }

    fn set_all(&mut self, name: &str) -> Result<Vec<String>, BusError> {
        if name == SET_POWER_INHIBITS {
            if !self.mirror.is_connected() {
                return Err(BusError::Disconnected(
                    "state mirror not connected".to_string(),
                ));
            }
            return Ok(self.mirror.get_set(name).into_iter().collect());
        }
        self.client.set_all(name)
    }

    fn queue_receive(&mut self, queue: &str, timeout_ms: u64) -> Result<Option<Vec<u8>>, BusError> {
        self.client.queue_receive(queue, timeout_ms)
    }

    fn queue_send(&mut self, queue: &str, payload: &[u8]) -> Result<(), BusError> {
        self.client.queue_send(queue, payload)
    }

    fn rpc_call(
        &mut self,
        method: &str,
        payload: &[u8],
        timeout_ms: u64,
    ) -> Result<Vec<u8>, BusError> {
        self.client.rpc_call(method, payload, timeout_ms)
    }
}

fn wait_for_seed(mirror: &StateMirror, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let gen = mirror.generation();
        if mirror.is_connected() {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        mirror.wait_change(gen, remaining.min(Duration::from_millis(50)));
    }
}
