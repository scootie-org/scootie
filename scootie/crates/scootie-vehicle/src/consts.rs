//! Wire constants, timings, channel names, and fault codes for `scootie-vehicle`.

// --------------------------------------------------------------------- states

/// The published `vehicle.state` strings. One variant per leaf the FSM can rest
/// in; the `at-rest` parent is never published.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VehicleState {
    Standby,
    Parked,
    HopOn,
    HopOnLearning,
    ReadyToDrive,
    WaitingSeatbox,
    ShuttingDown,
    /// Silent brake-hold wait. Its published `vehicle.state` stays **`parked`**
    /// during the silent 15 s wait, which is why it is a distinct FSM leaf with
    /// the same wire string as [`VehicleState::Parked`].
    HibernationInitialHold,
    /// Publishes `waiting-hibernation`.
    HibernationAwaitingConfirm,
    /// Publishes `waiting-hibernation-seatbox`.
    HibernationSeatbox,
    /// Publishes `waiting-hibernation-confirm`.
    HibernationConfirm,
}

impl VehicleState {
    pub fn wire(self) -> &'static str {
        match self {
            VehicleState::Standby => "stand-by",
            VehicleState::Parked => "parked",
            VehicleState::HopOn => "hop-on",
            VehicleState::HopOnLearning => "hop-on-learning",
            VehicleState::ReadyToDrive => "ready-to-drive",
            VehicleState::WaitingSeatbox => "waiting-seatbox",
            VehicleState::ShuttingDown => "shutting-down",
            // Hibernation leaves map to their wire state strings.
            VehicleState::HibernationInitialHold => "parked",
            VehicleState::HibernationAwaitingConfirm => "waiting-hibernation",
            VehicleState::HibernationSeatbox => "waiting-hibernation-seatbox",
            VehicleState::HibernationConfirm => "waiting-hibernation-confirm",
        }
    }

    /// Whether this leaf is a child of the `at-rest` parent (the family the
    /// auto-standby timer is owned by).
    pub fn in_at_rest_family(self) -> bool {
        matches!(
            self,
            VehicleState::Parked | VehicleState::HopOn | VehicleState::HopOnLearning
        )
    }

    /// Whether this leaf is a child of the `hibernation` parent, which owns the
    /// `unlock` / `kickstand-up` cancels shared by every substate.
    pub fn in_hibernation_family(self) -> bool {
        matches!(
            self,
            VehicleState::HibernationInitialHold
                | VehicleState::HibernationAwaitingConfirm
                | VehicleState::HibernationSeatbox
                | VehicleState::HibernationConfirm
        )
    }

    /// Decode a saved `vehicle.state` into a state a restart may resume into.
    ///
    /// The encode and decode directions are deliberately asymmetric for
    /// hibernation states:
    ///
    /// * `waiting-hibernation` decodes back to
    ///   [`HibernationInitialHold`](VehicleState::HibernationInitialHold), whose
    ///   own published state is `parked` (silent 15 s brake-hold wait), so a
    ///   restart during the sequence publishes `parked` and re-runs the hold.
    /// * `parked` decodes to [`Parked`](VehicleState::Parked).
    ///
    /// Anything else (e.g. `updating`, a typo, or a value from a future
    /// release) returns `None` and is refused on restart.
    pub fn from_restorable_wire(s: &str) -> Option<VehicleState> {
        Some(match s {
            "stand-by" => VehicleState::Standby,
            "parked" => VehicleState::Parked,
            "ready-to-drive" => VehicleState::ReadyToDrive,
            "hop-on" => VehicleState::HopOn,
            "hop-on-learning" => VehicleState::HopOnLearning,
            "waiting-seatbox" => VehicleState::WaitingSeatbox,
            // Deliberately asymmetric: `waiting-hibernation` restarts in
            // `HibernationInitialHold` (which publishes `parked`).
            "waiting-hibernation" => VehicleState::HibernationInitialHold,
            // Wire alias decoded to `HibernationAwaitingConfirm`.
            "waiting-hibernation-advanced" => VehicleState::HibernationAwaitingConfirm,
            "waiting-hibernation-seatbox" => VehicleState::HibernationSeatbox,
            "waiting-hibernation-confirm" => VehicleState::HibernationConfirm,
            _ => return None,
        })
    }
}

// -------------------------------------------------------------- digital lines

/// Digital input channel names.
pub const IN_KICKSTAND: &str = "kickstand";
pub const IN_SEATBOX_BUTTON: &str = "seatbox_button";
pub const IN_SEATBOX_LOCK_SENSOR: &str = "seatbox_lock_sensor";
pub const IN_BRAKE_LEFT: &str = "brake_left";
pub const IN_BRAKE_RIGHT: &str = "brake_right";
pub const IN_BLINKER_LEFT: &str = "blinker_left";
pub const IN_BLINKER_RIGHT: &str = "blinker_right";
pub const IN_HORN_BUTTON: &str = "horn_button";
pub const IN_HANDLEBAR_LOCK_SENSOR: &str = "handlebar_lock_sensor";
/// `handlebar_position` — the steering lock's detent sensor. In position means
/// the bars can be locked; also published as `vehicle.handlebar:position` for
/// `scootie-alarm`.
pub const IN_HANDLEBAR_POSITION: &str = "handlebar_position";
/// `48v_detect` — the 48 V rail sensor, published as `vehicle.main-power`;
/// `scootie-ecu` gates the ECU on it.
pub const IN_48V_DETECT: &str = "48v_detect";

/// Digital output channel names.
pub const OUT_SEATBOX_LOCK: &str = "seatbox_lock";
pub const OUT_HORN: &str = "horn";
pub const OUT_ENGINE_BRAKE: &str = "engine_brake";
pub const OUT_HANDLEBAR_LOCK_CLOSE: &str = "handlebar_lock_close";
pub const OUT_HANDLEBAR_LOCK_OPEN: &str = "handlebar_lock_open";
pub const OUT_DASHBOARD_POWER: &str = "dashboard_power";
pub const OUT_ENGINE_POWER: &str = "engine_power";

// ------------------------------------------------------------------- led cues

/// LED cue indices for state transitions, brake light, and blinkers.
pub const CUE_ALL_OFF: u8 = 0;
pub const CUE_STANDBY_TO_PARKED_BRAKE_OFF: u8 = 1;
pub const CUE_STANDBY_TO_PARKED_BRAKE_ON: u8 = 2;
pub const CUE_PARKED_TO_DRIVE: u8 = 3;
pub const CUE_BRAKE_OFF_TO_ON: u8 = 4;
pub const CUE_BRAKE_ON_TO_OFF: u8 = 5;
pub const CUE_DRIVE_TO_PARKED: u8 = 6;
pub const CUE_PARKED_TO_STANDBY_BRAKE_OFF: u8 = 7;
pub const CUE_PARKED_TO_STANDBY_BRAKE_ON: u8 = 8;
pub const CUE_BLINK_NONE: u8 = 9;
pub const CUE_BLINK_LEFT: u8 = 10;
pub const CUE_BLINK_RIGHT: u8 = 11;
pub const CUE_BLINK_BOTH: u8 = 12;

// ---------------------------------------------------------------- timings (ms)

/// 1 s park-debounce window.
pub const T_PARK_DEBOUNCE: u64 = 1_000;
/// Shutdown dwell before standby.
pub const T_SHUTDOWN_TIMEOUT: u64 = 5_000;
/// Seatbox-close window after a keycard lock.
pub const T_WAITING_SEATBOX: u64 = 30_000;
/// The silent brake-hold before hibernation is announced.
pub const T_HIBERNATION_INITIAL: u64 = 15_000;
/// The `waiting-hibernation` window to confirm (keycard / seatbox close /
/// force), after which the request is abandoned back to `parked`.
pub const T_HIBERNATION_CONFIRM: u64 = 30_000;
/// The force window while **both** levers stay held in awaiting-confirm: the
/// levers being held at expiry advances straight to the final confirm. Wired
/// into the timer, so changing it changes rider-visible behaviour.
pub const T_HIBERNATION_FORCE: u64 = 15_000;
/// The final confirmation dwell before the vehicle shuts down to hibernate.
pub const T_HIBERNATION_FINAL: u64 = 3_000;
/// Seatbox solenoid pulse duration.
pub const T_SEATBOX_PULSE: u64 = 200;
/// Blinker cycle duration (shared with the dashboard indicator animation).
pub const T_BLINKER_CYCLE: u64 = scootie_led::BLINK_CYCLE_MS;
/// DBC LED mirror sampling period (30 Hz).
pub const T_DBC_LED_SAMPLE: u64 = 33;
/// Boot-ready green LED hold before turning off.
pub const T_BOOT_LED_OFF: u64 = 2_000;
/// Maximum age of an ECU standstill sample accepted for steering lock.
pub const T_MOTION_PROOF_MAX_AGE: u64 = 5_000;
/// Keycard-tap sequence window.
pub const T_KEYCARD_TAP_WINDOW: u64 = 3_000;
/// Taps needed for the force-standby gesture.
pub const KEYCARD_FORCE_STANDBY_TAPS: u32 = 3;
/// How long the usb0 gate waits for the keycard pairing counts.
pub const T_USB0_GATE_WAIT: u64 = 30_000;
/// How often that wait re-reads the counts.
pub const T_USB0_GATE_POLL: u64 = 500;
/// Boot failsafe for the `usb0` gate: if `system.usb0-gate` is still absent
/// this long after `start()`, the recovery link is raised regardless of the
/// policy resolution.
pub const T_USB0_FAILSAFE: u64 = 120_000;
/// Default auto-standby seconds (`settings.capnp` `scooter.auto-standby-seconds`).
pub const AUTO_STANDBY_DEFAULT_S: u32 = 900;
/// DBC update watchdog fallback timeout: used when no DBC updater heartbeat
/// has been observed yet, because cutting power early could interrupt an
/// install.
pub const T_DBC_WATCHDOG: u64 = 15 * 60 * 1_000;
/// DBC update watchdog timeout once a DBC OTA heartbeat has been seen: a
/// silent update really is wedged, so three minutes is plenty.
pub const T_DBC_HEARTBEAT: u64 = 3 * 60 * 1_000;
/// How long the watchdog's dashboard cut is deferred: scheduled rather than
/// synchronous, so a wedged DBC still gets the same five seconds a clean
/// shutdown gives it.
pub const T_DASHBOARD_CUT_DELAY: u64 = 5_000;

/// Handlebar lock solenoid pulse dwell.
pub const T_HANDLEBAR_PULSE: u64 = 1_100;
/// How long the rider has to move the bars into the lock detent before the
/// attempt is abandoned.
pub const T_HANDLEBAR_LOCK_WINDOW: u64 = 60_000;
/// Sensor-verified handlebar lock actuation retries and retry delay.
pub const HANDLEBAR_LOCK_RETRIES: u32 = 3;
pub const T_HANDLEBAR_RETRY_DELAY: u64 = 500;
/// Handlebar unlock retries before the backoff grows.
pub const HANDLEBAR_UNLOCK_RETRIES: u32 = 3;
/// Maximum total handlebar unlock attempts before raising
/// [`FAULT_STEERING_UNLOCK_FAILED`] and cancelling verification.
pub const HANDLEBAR_UNLOCK_MAX_ATTEMPTS: u32 = 6;
/// Initial delay between handlebar unlock retries.
pub const T_HANDLEBAR_UNLOCK_DELAY: u64 = 500;

/// Gesture thresholds for long-tap, hold, and double-tap detection.
pub const T_GESTURE_LONG_TAP: u64 = 800;
pub const T_GESTURE_HOLD: u64 = 3_000;
pub const T_GESTURE_DOUBLE_TAP: u64 = 800;

/// Minimum non-zero value for `scooter.lock-on-bluetooth-disconnect-seconds`.
pub const LOCK_ON_DISCONNECT_MIN_S: u32 = 5;

/// How long a **non-force** `dashboard:off` waits after requesting the DBC halt
/// before the rail is cut (`dbc:command poweroff`, consumed by `scootie-update`
/// on the DBC to flush its store before power loss). The `:force` form skips
/// this grace window.
pub const T_DBC_POWEROFF_GRACE: u64 = 4_000;

// ---------------------------------------------------------------- settings keys

pub const S_AUTO_STANDBY: &str = "scooter.auto-standby-seconds";
pub const S_BRAKE_HIBERNATION: &str = "scooter.brake-hibernation";
pub const S_OPEN_SEATBOX_ON_UNLOCK: &str = "scooter.open-seatbox-on-unlock";
pub const S_ONBOARDING_COMPLETED: &str = "scooter.onboarding-completed";
pub const S_USB0_POLICY: &str = "scooter.usb0-policy";
pub const S_LOCK_ON_BLE_DISCONNECT: &str = "scooter.lock-on-bluetooth-disconnect-seconds";
pub const S_HORN_ENABLE: &str = "scooter.enable-horn";
pub const S_HORN_SEATBOX_OPEN: &str = "scooter.horn-when-seatbox-open";
pub const S_HANDLEBAR_UNLOCKED: &str = "scooter.handlebar-unlocked";
/// `scooter.dbc-blinker-led` = `enabled` mirrors the blinker fade on the DBC's
/// LP5562.
pub const S_DBC_BLINKER_LED: &str = "scooter.dbc-blinker-led";

// ------------------------------------------------------------------- bus names

/// Command queues this service consumes.
pub const Q_STATE: &str = "scooter:state";
pub const Q_SEATBOX: &str = "scooter:seatbox";
pub const Q_BLINKER: &str = "scooter:blinker";
pub const Q_HOP_ON: &str = "scooter:hop-on";
pub const Q_HORN: &str = "scooter:horn";
pub const Q_HARDWARE: &str = "scooter:hardware";
pub const Q_GOVERNOR: &str = "scooter:governor";
/// `scooter:led:cue` / `scooter:led:fade` — diagnostic LED playback commands.
pub const Q_LED_CUE: &str = "scooter:led:cue";
pub const Q_LED_FADE: &str = "scooter:led:fade";
/// `scooter:led:ring` — local-only LP5562 ring LED override (`rgb:...`,
/// `blink:...`, `off`), owned exclusively by `scootie-vehicle`.
pub const Q_LED_RING: &str = "scooter:led:ring";
/// The DBC OTA lifecycle queue (`scooter:update`). The DBC's `scootie-update`
/// announces `start-dbc` / `complete-dbc` here (`scootie-update/src/bus.rs`
/// `Q_UPDATE`), and `scootie-vehicle` holds dashboard power for the duration.
pub const Q_UPDATE: &str = "scooter:update";

/// `scooter:power` — the power command queue (`scootie-pm/src/bus.rs` `Q_POWER`).
/// The vehicle pushes `hibernate-manual` (physical confirm at standby) and
/// `hibernate-cancel` (a cancel while a request is armed) here.
pub const Q_POWER: &str = "scooter:power";
/// The `power-manager` hash field carrying the request id a `prepare-hibernate`
/// must still match.
pub const F_HIBERNATE_REQUEST_ID: &str = "hibernate-request-id";

/// The lifecycle payloads the DBC's updater emits (`scootie-update` `install_artifact`).
pub const CMD_UPDATE_START_DBC: &str = "start-dbc";
pub const CMD_UPDATE_COMPLETE_DBC: &str = "complete-dbc";

/// Every command queue the service drains, in order.
pub const COMMAND_QUEUES: &[&str] = &[
    Q_STATE, Q_SEATBOX, Q_BLINKER, Q_HOP_ON, Q_HORN, Q_HARDWARE, Q_UPDATE, Q_LED_CUE, Q_LED_FADE,
    Q_LED_RING,
];

/// On-wire role codes carried in `scootie_bus::Origin::Remote::role`:
/// the tag byte is the role (`1` owner, `2` guest).
pub const ORIGIN_ROLE_OWNER: u8 = 1;
pub const ORIGIN_ROLE_GUEST: u8 = 2;

/// The one queue↔method table: `(queue, verb, method id)`, `verb == None`
/// matching any payload on that queue. It lives next to [`COMMAND_QUEUES`] so
/// the consumer's authorization decision can never drift from the queue list.
///
/// A command absent from this table (or a queue absent from it) is
/// **local-only**: `Origin::Local` may run it, a remote tag is refused. That is
/// the deny-by-default rule for verbs the tunnel has no method for.
pub const COMMAND_METHODS: &[(&str, Option<&str>, u16)] = &[
    (Q_STATE, Some("unlock"), 0x0201),          // vehicle.unlock (RIDE)
    (Q_STATE, Some("lock"), 0x0200),            // vehicle.lock (RIDE)
    (Q_STATE, Some("force-lock"), 0x0200),      // vehicle.lock (RIDE)
    (Q_STATE, Some("lock-hibernate"), 0x0205),  // vehicle.hibernate (CONTROL)
    (Q_SEATBOX, Some("open"), 0x0202),          // vehicle.seatbox_open (RIDE)
    (Q_BLINKER, None, 0x0203),                  // vehicle.blinker (RIDE)
    (Q_HORN, None, 0x0204),                     // vehicle.alarm (RIDE)
    (Q_HARDWARE, Some("dashboard:on"), 0x0807), // system.dbc_power (CONTROL)
    (Q_HARDWARE, Some("dashboard:off"), 0x0807), // system.dbc_power (CONTROL)
];

/// The method a queue command requires, or `None` when it is local-only.
pub fn command_method(queue: &str, payload: &str) -> Option<u16> {
    COMMAND_METHODS
        .iter()
        .find(|(q, verb, _)| *q == queue && verb.is_none_or(|v| v == payload))
        .map(|(_, _, id)| *id)
}

/// The queue the DBC halt request rides.
/// The consumer is the DBC's `scootie-update`: it stops taking work and `sync`s
/// the persistent store before the rail cut (the display stops with the rail;
/// the DBC's OS root is a read-only squashfs).
pub const Q_DBC_COMMAND: &str = "dbc:command";
/// The topic a button edge is published on.
pub const TOPIC_BUTTONS: &str = "buttons";
/// The topic the synthesized gestures ride (`input-events`):
/// `source:press|release|tap|long-tap|hold|double-tap`.
pub const TOPIC_INPUT_EVENTS: &str = "input-events";
/// The topic the `seatbox:opened` event rides.
pub const TOPIC_VEHICLE: &str = "vehicle";

/// Topic retention bound; these are edge notifications, not a log.
pub const TOPIC_MAX_LEN: u32 = 32;

// ------------------------------------------------------------------- OTA seam

/// The `vehicle` hash field the DBC's boot guard reads to defer a boot-region
/// write while an update is in progress (`vehicle.dbc-updating`).
pub const F_DBC_UPDATING: &str = "dbc-updating";
/// The `vehicle` hash field naming the state a restore is about to enter.
/// Folded into the service's own hash as a free-form field so no separate
/// registry key is needed.
pub const F_RESTORE_ATTEMPT: &str = "restore-attempt";
/// The bus set of free-form suspend inhibitors. A member is `who` with an
/// optional `:<block|delay|suspend-only>` suffix.
pub const SET_POWER_INHIBITS: &str = "power:inhibits";
/// The vehicle's OTA lifecycle inhibitor: a DBC update must not block a
/// reboot/hibernate, but it does keep the MDB awake.
pub const INHIBIT_DBC_UPDATE: &str = "dbc-update:suspend-only";
/// The install-time reboot block in `power:inhibits` (`install:dbc`). The
/// installer owns it — `scootie-vehicle` never sets it — but it is removed at
/// three points so a finished, failed or wedged install cannot leave the MDB
/// unable to reboot: `complete-dbc`, watchdog expiry, and a non-restore boot.
///
/// This is the **`who`** of the member, not the whole member: the shared
/// grammar is `who[:type]` with the type omitted for `block`, so
/// `install:dbc` and `install:dbc:block` are the same hold. Compare through
/// [`inhibitor_who`] / [`holds_dbc_install`], never with `==` on a member.
pub const INHIBIT_DBC_INSTALL: &str = "install:dbc";

pub use scootie_bus::inhibitor_who;

/// Does this set of members hold the DBC rootfs install closed? Matched by
/// `who` so a producer may emit the plain block form or the explicit
/// `install:dbc:block` and both are seen.
pub fn holds_dbc_install(members: &[String]) -> bool {
    members
        .iter()
        .any(|m| inhibitor_who(m) == INHIBIT_DBC_INSTALL)
}
/// The `ota` hash field carrying the DBC install status read at boot restore.
pub const OTA_STATUS_DBC: &str = "status:dbc";
/// The `ota` hash field that marks a DBC OTA heartbeat: once it has ever been
/// seen, the update watchdog drops to [`T_DBC_HEARTBEAT`].
pub const OTA_HEARTBEAT_DBC: &str = "heartbeat:dbc";
/// The suffix every `ota` field the DBC owns carries; the watchdog resets on any
/// of their changes.
pub const OTA_DBC_SUFFIX: &str = ":dbc";
/// Map updates run on the DBC too; their `ota` fields keep the DBC watchdog alive.
pub const OTA_MAP_SUFFIX: &str = ":map";
/// The DBC install statuses that mean an update was in flight at boot.
pub const OTA_STATUS_IN_FLIGHT: &[&str] = &["downloading", "preparing", "installing"];

// ------------------------------------------------------------------- fault codes

/// Vehicle fault codes published under [`FAULT_GROUP`].
pub const FAULT_STEERING_UNLOCK_FAILED: u8 = 2;
pub const FAULT_ENGINE_POWER_OUTPUT: u8 = 3;
pub const FAULT_DASHBOARD_POWER_OUTPUT: u8 = 4;
pub const FAULT_ENGINE_BRAKE_OUTPUT: u8 = 5;
pub const FAULT_SEATBOX_LOCK_OUTPUT: u8 = 6;
pub const FAULT_ECU_HELD_UNPOWERED: u8 = 7;
pub const FAULT_STATE_RESTORE_REFUSED: u8 = 20;
/// Fault group name for vehicle faults on the bus.
pub const FAULT_GROUP: &str = "vehicle";

#[cfg(test)]
#[path = "../tests/unit/consts.rs"]
mod tests;
