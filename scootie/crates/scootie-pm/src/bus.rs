//! The state-key handles, wire names and field names the power manager reads
//! and writes, plus the [`Bus`] abstraction and [`LiveBus`] (a
//! [`scootie_bus::MirroredClient`]).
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

use std::time::Duration;

use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::{
    DisconnectPolicy, MirrorMeta, MirroredClient, MirroredClientBuilder, QueueBus, RpcBus, SetBus,
    StateBus, StateMirror,
};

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

/// Command queues subscribed for push readiness (`QueueReady`) by [`LiveBus`].
pub const WATCHED_QUEUES: &[&str] = &[Q_POWER, Q_GOVERNOR];

/// Bus surface used by [`crate::Service`]: composed directly from
/// [`scootie_bus`] capability traits (implemented for both `Client` and
/// [`MirroredClient`]).
pub trait Bus: StateBus + QueueBus + SetBus + RpcBus + MirrorMeta {}

impl<T: StateBus + QueueBus + SetBus + RpcBus + MirrorMeta + ?Sized> Bus for T {}

/// Production bus adapter for `scootie-pm`: writes, queues and RPCs go through
/// a `Client`, while watched state keys, [`SET_POWER_INHIBITS`], and
/// [`WATCHED_QUEUES`] readiness are served in memory from a push-based
/// [`StateMirror`].
pub type LiveBus = MirroredClient;

/// Configure a [`MirroredClientBuilder`] for `scootie-pm` watching all
/// [`WATCHED_STATE_KEYS`], [`SET_POWER_INHIBITS`], and [`WATCHED_QUEUES`] with
/// fail-closed reads and own-write synchronization.
pub fn live_bus_builder() -> MirroredClientBuilder {
    let mut builder = StateMirror::builder();
    for &key in WATCHED_STATE_KEYS {
        builder = builder.state_all(key);
    }
    builder = builder.set(SET_POWER_INHIBITS);
    for &queue in WATCHED_QUEUES {
        builder = builder.queue(queue);
    }
    MirroredClient::builder(builder.build())
        .disconnect_policy(DisconnectPolicy::FailClosed)
        .sync_own_writes(Duration::from_millis(20))
}
