//! The vehicle service: the FSM driver, GPIO/LED actions, and bus plumbing.
//!
//! Runs as an explicit, virtual-clock-driven state machine:
//!
//! * [`Service::input`] delivers a physical GPIO-interrupt edge;
//! * [`Service::pump`] diffs watched bus keys and dispatches change events;
//! * [`Service::drain_commands`] drains command queues non-blockingly;
//! * [`Service::advance_to`] fires timers in deadline order.
//!
//! **Clock contract.** Production deadlines use CLOCK_MONOTONIC, initialized
//! before startup actions. Wall time is read separately for published timestamps
//! and trip dates. `advance_to` retains deterministic replay for test clocks;
//! the production scheduler coalesces overdue recurring work at actual time.

mod actuators;
mod blinker;
mod dbc_ota;
mod fsm_actions;
mod input;
mod usb0;
mod watchers;

use std::collections::{BTreeMap, BTreeSet};

use scootie_bus::broker::{field_text, Val};
use scootie_bus::state_keys_capnp::StateKey;

use crate::bus::{Bus, TripBus};
use crate::consts::*;
use crate::device::VehicleHardware;
use crate::fsm::Event;
use crate::led_curves;
use crate::trip::Trip;

use blinker::{next_blinker_replay_ms, Blinker, RingOverride};
use input::Gesture;
pub use usb0::Usb0Gate;

/// Runtime configuration with production timing defaults.
#[derive(Clone, Debug)]
pub struct ServiceConfig {
    pub park_debounce_ms: u64,
    pub shutdown_timeout_ms: u64,
    pub waiting_seatbox_timeout_ms: u64,
    pub seatbox_pulse_ms: u64,
    pub blinker_cycle_ms: u64,
    pub usb0_gate_wait_ms: u64,
    pub usb0_gate_poll_ms: u64,
    /// Handlerbar-lock coil dwell before coasting both outputs low.
    pub handlebar_lock_pulse_ms: u64,
    /// Broker socket for the trip checkpoint worker (`None` = in-memory
    /// counter for host tests and harness scenarios).
    pub trip_counter_socket: Option<std::path::PathBuf>,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        ServiceConfig {
            park_debounce_ms: T_PARK_DEBOUNCE,
            shutdown_timeout_ms: T_SHUTDOWN_TIMEOUT,
            waiting_seatbox_timeout_ms: T_WAITING_SEATBOX,
            seatbox_pulse_ms: T_SEATBOX_PULSE,
            blinker_cycle_ms: T_BLINKER_CYCLE,
            usb0_gate_wait_ms: T_USB0_GATE_WAIT,
            usb0_gate_poll_ms: T_USB0_GATE_POLL,
            handlebar_lock_pulse_ms: T_HANDLEBAR_PULSE,
            trip_counter_socket: None,
        }
    }
}

/// Actuator safety interlocks: ECU stopped proof, coil energization tracking,
/// pulse suspend-inhibit ownership, hardware readiness, and deduplicated
/// refusal warnings.
#[derive(Default)]
struct ActuatorSafetyState {
    motion_sample: Option<(u64, bool)>,
    motion_source: Option<String>,
    motion_sequence: u64,
    pending_engine_poweroff: bool,
    lock_close_active: bool,
    hardware_ready: Option<bool>,
    last_logged_refusal: Option<String>,
    pulse_inhibit_owned: bool,
    pulse_permitted: bool,
    coil_maybe_high: [bool; 3],
}

/// Cached broker settings (never read before the broker's state-ready barrier).
struct SettingsCache {
    auto_standby_seconds: u32,
    open_seatbox_on_unlock: bool,
    onboarding_completed: bool,
    usb0_policy: String,
    /// `scooter.lock-on-bluetooth-disconnect-seconds`.
    lock_on_ble_disconnect_seconds: u32,
    /// `scooter.enable-horn`: `"true"` (default), `"false"` or `"in-drive"`.
    horn_enable_mode: String,
    /// `scooter.horn-when-seatbox-open` (default false: an open lid resting on
    /// the button is muted).
    horn_when_seatbox_open: bool,
    /// `scooter.handlebar-unlocked` service mode: suppress auto re-lock.
    handlebar_unlocked_override: bool,
    /// `scooter.brake-hibernation` setting.
    brake_hibernation_enabled: bool,
    /// `scooter.dbc-blinker-led`: mirror active blinker fade on the DBC LP5562.
    dbc_blinker_led: bool,
}

impl Default for SettingsCache {
    fn default() -> Self {
        Self {
            auto_standby_seconds: AUTO_STANDBY_DEFAULT_S,
            open_seatbox_on_unlock: false,
            onboarding_completed: false,
            usb0_policy: "auto".to_string(),
            lock_on_ble_disconnect_seconds: 0,
            horn_enable_mode: "true".to_string(),
            horn_when_seatbox_open: false,
            handlebar_unlocked_override: false,
            brake_hibernation_enabled: true,
            dbc_blinker_led: false,
        }
    }
}

/// `usb0` recovery gate state, polling deadlines, boot failsafe, and observed
/// keycard pairing counts.
struct Usb0GateState {
    gate: Usb0Gate,
    resolve_at: Option<u64>,
    hard_deadline: Option<u64>,
    /// The boot failsafe (`T_USB0_FAILSAFE` after `start`): fires unless a
    /// gate decision has been recorded on the bus by then.
    failsafe_at: Option<u64>,
    keycard_master_count: Option<i64>,
    keycard_authorized_count: Option<i64>,
}

impl Default for Usb0GateState {
    fn default() -> Self {
        Self {
            gate: Usb0Gate::Unknown,
            resolve_at: None,
            hard_deadline: None,
            failsafe_at: None,
            keycard_master_count: None,
            keycard_authorized_count: None,
        }
    }
}

/// DBC OTA lifecycle seam: `vehicle.dbc-updating`, two-timeout watchdog,
/// deferred dashboard cut, and clean poweroff tracking.
#[derive(Default)]
struct DbcOtaState {
    updating: bool,
    heartbeat_seen: bool,
    watchdog_at: Option<u64>,
    /// The watchdog's or `dashboard:off`'s scheduled dashboard cut deadline.
    dashboard_cut_at: Option<u64>,
    poweroff_sent: bool,
}

/// Hibernation request flags and state-scoped timers.
#[derive(Default)]
struct HibernationState {
    request: bool,
    /// Set only by physical brake-hold confirm so PM-originated preparations do
    /// not overwrite PM's timed intent at standby.
    physical_request: bool,
    initial_at: Option<u64>,
    confirm_at: Option<u64>,
    force_at: Option<u64>,
    final_at: Option<u64>,
}

/// Steering lock sensor latch, positioning window, and lock/unlock retry loops.
struct SteeringLockState {
    unlocked: bool,
    latched_locked: bool,
    coast_at: Option<u64>,
    /// 60 s positioning window while bars are out of the lock detent.
    lock_window_at: Option<u64>,
    /// Sensor-verification deadline of the current lock attempt.
    lock_verify_at: Option<u64>,
    lock_attempts: u32,
    /// Hop-on lock ownership: set when confirmed, consumed on hop-on exit.
    hop_on_lock_owned: bool,
    /// Unlock retry loop's next verification deadline.
    unlock_at: Option<u64>,
    unlock_attempts: u32,
}

impl Default for SteeringLockState {
    fn default() -> Self {
        Self {
            unlocked: false,
            latched_locked: true,
            coast_at: None,
            lock_window_at: None,
            lock_verify_at: None,
            lock_attempts: 0,
            hop_on_lock_owned: false,
            unlock_at: None,
            unlock_attempts: 0,
        }
    }
}

/// Blinker cadence, DBC LP5562 30 Hz blinker mirror, and local-only ring LED
/// override (`scooter:led:ring`).
struct BlinkerMirrorState {
    blinker: Blinker,
    start_ms: u64,
    tick_at: Option<u64>,
    /// Loaded fade/cue set for the blinker mirror; empty falls back to 50% square.
    led_curves: led_curves::CurveLibrary,
    /// A DBC blinker mirror run is live.
    dbc_led_run: bool,
    /// 30 Hz mirror sample deadline while a run is live.
    dbc_led_at: Option<u64>,
    /// Last brightness written in this run; writes only on change.
    dbc_led_last: Option<u8>,
    /// Run colour: `blinker_green` for one side, `blinker_red` for both.
    dbc_led_color: &'static str,
    /// Fade behind the run's cue, resolved once at start.
    dbc_led_fade: Option<led_curves::Fade>,
    /// Missing-i²c warning logged once per process.
    dbc_led_warned: bool,
    /// Active ring LED override from `scooter:led:ring` (takes priority over
    /// blinker mirroring while present).
    ring_override: Option<RingOverride>,
    boot_led_off_at: Option<u64>,
}

impl Default for BlinkerMirrorState {
    fn default() -> Self {
        Self {
            blinker: Blinker::Off,
            start_ms: 0,
            tick_at: None,
            led_curves: led_curves::CurveLibrary::default(),
            dbc_led_run: false,
            dbc_led_at: None,
            dbc_led_last: None,
            dbc_led_color: "blinker_green",
            dbc_led_fade: None,
            dbc_led_warned: false,
            ring_override: None,
            boot_led_off_at: None,
        }
    }
}

/// Keycard multi-tap sequence state (3 taps + brake = force-standby).
#[derive(Default)]
struct KeycardTapState {
    taps: u32,
    last_tap_ms: u64,
    /// Whether any tap has occurred yet (`now == 0` is a valid virtual-clock time).
    tapped: bool,
}

pub struct Service {
    cfg: ServiceConfig,
    now: u64,
    realtime: bool,

    state: VehicleState,
    dashboard_ready: bool,
    pending_unlock: bool,
    menu_open: bool,
    last_ble_status: Option<String>,
    keyless_countdown_active: bool,

    // Core FSM / actuator timers
    rtd_entry_ms: Option<u64>,
    park_debounce_at: Option<u64>,
    shutdown_at: Option<u64>,
    waiting_seatbox_at: Option<u64>,
    auto_standby_at: Option<u64>,
    seatbox_pulse_off_at: Option<u64>,

    // Decomposed subsystem state
    safety: ActuatorSafetyState,
    settings: SettingsCache,
    usb0: Usb0GateState,
    dbc_ota: DbcOtaState,
    hibernation: HibernationState,
    steering: SteeringLockState,
    blinker: BlinkerMirrorState,
    keycard: KeycardTapState,

    /// Synthesized gesture state per input source.
    gestures: BTreeMap<String, Gesture>,
    /// Watcher diff baselines (the hash-watcher's "already delivered" memory).
    seen: BTreeMap<String, String>,

    /// Ordered, human-readable record of everything the service *did* — device
    /// writes, bus publishes, transitions. Compiled only for tests.
    #[cfg(any(test, feature = "test-support"))]
    journal: Vec<String>,

    /// In-process trip counter (module `trip`).
    trip: Trip,
    trip_work_at: u64,
    trip_work_failed: bool,
}

/// Kernel monotonic milliseconds shared with evdev and ECU motion evidence.
pub use scootie_bus::sys::monotonic_ms;

impl Service {
    pub fn new(cfg: ServiceConfig) -> Service {
        let trip = Trip::new(cfg.trip_counter_socket.clone());
        Service {
            cfg,
            now: 0,
            realtime: false,
            state: VehicleState::Standby,
            dashboard_ready: false,
            pending_unlock: false,
            menu_open: false,
            last_ble_status: None,
            keyless_countdown_active: false,
            rtd_entry_ms: None,
            park_debounce_at: None,
            shutdown_at: None,
            waiting_seatbox_at: None,
            auto_standby_at: None,
            seatbox_pulse_off_at: None,
            safety: ActuatorSafetyState::default(),
            settings: SettingsCache::default(),
            usb0: Usb0GateState::default(),
            dbc_ota: DbcOtaState::default(),
            hibernation: HibernationState::default(),
            steering: SteeringLockState::default(),
            blinker: BlinkerMirrorState::default(),
            keycard: KeycardTapState::default(),
            gestures: BTreeMap::new(),
            seen: BTreeMap::new(),
            #[cfg(any(test, feature = "test-support"))]
            journal: Vec::new(),
            trip,
            trip_work_at: 0,
            trip_work_failed: false,
        }
    }

    // ---------------------------------------------------------------- accessors

    /// Select the real monotonic scheduler before calling start().
    pub fn use_realtime_clock(&mut self) {
        self.realtime = true;
        self.now = monotonic_ms();
    }

    pub fn refresh_clock(&mut self) {
        if self.realtime {
            self.now = self.now.max(monotonic_ms());
        }
    }

    pub(super) fn wall_ms(&self) -> u64 {
        if self.realtime {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0)
        } else {
            self.now
        }
    }

    pub fn hardware_setup_allowed(&self) -> bool {
        self.state != VehicleState::ReadyToDrive
            && self.steering.coast_at.is_none()
            && self.seatbox_pulse_off_at.is_none()
    }

    pub fn now(&self) -> u64 {
        self.now
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn state(&self) -> VehicleState {
        self.state
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn dashboard_ready(&self) -> bool {
        self.dashboard_ready
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn journal(&self) -> &[String] {
        &self.journal
    }

    /// First journal index containing `needle`, if the service ever did it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn journal_pos(&self, needle: &str) -> Option<usize> {
        self.journal.iter().position(|l| l.contains(needle))
    }

    /// The earliest armed timer, or `None`.
    pub fn next_deadline(&self) -> Option<u64> {
        let gesture = self
            .gestures
            .values()
            .flat_map(|g| [g.long_at, g.hold_at])
            .flatten()
            .min();
        [
            self.park_debounce_at,
            self.shutdown_at,
            self.waiting_seatbox_at,
            self.auto_standby_at,
            self.seatbox_pulse_off_at,
            self.steering.coast_at,
            self.steering.lock_window_at,
            self.steering.lock_verify_at,
            self.steering.unlock_at,
            self.hibernation.initial_at,
            self.hibernation.confirm_at,
            self.hibernation.force_at,
            self.hibernation.final_at,
            self.blinker.tick_at,
            self.blinker.dbc_led_at,
            self.blinker.ring_next_deadline(),
            self.blinker.boot_led_off_at,
            self.usb0.resolve_at,
            self.usb0.failsafe_at,
            self.dbc_ota.watchdog_at,
            self.dbc_ota.dashboard_cut_at,
            gesture,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    // ------------------------------------------------------------------- output

    /// Record a test-only journal entry without formatting or allocating in
    /// production builds.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn record_journal(&mut self, entry: &str) {
        const JOURNAL_CAP: usize = 4096;
        if self.journal.len() >= JOURNAL_CAP {
            self.journal.drain(..JOURNAL_CAP / 2);
        }
        self.journal.push(format!("{entry}@{}", self.now));
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline]
    pub(super) fn record_journal(&mut self, _entry: &str) {}

    /// Lazily format and record a test-only journal entry (zero cost in
    /// production builds).
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn record_journal_fmt(&mut self, build: impl FnOnce() -> String) {
        let entry = build();
        self.record_journal(&entry);
    }

    #[cfg(not(any(test, feature = "test-support")))]
    #[inline]
    pub(super) fn record_journal_fmt(&mut self, _build: impl FnOnce() -> String) {}

    /// Log an operational decision at `info`, clearing any repeated-refusal
    /// deduplication memory, and mirror it to the test journal.
    pub(super) fn log_info(&mut self, msg: &str) {
        self.safety.last_logged_refusal = None;
        log::info!("{msg}");
        self.record_journal(msg);
    }

    /// Log a deduplicated operational warning/refusal at `warn`, suppressing
    /// consecutive identical messages, and mirror it to the test journal.
    pub(super) fn log_refusal(&mut self, msg: &str) {
        if self.safety.last_logged_refusal.as_deref() != Some(msg) {
            log::warn!("{msg}");
            self.safety.last_logged_refusal = Some(msg.to_string());
        }
        self.record_journal(msg);
    }

    pub(super) fn cue(&mut self, dev: &mut dyn VehicleHardware, cue: u8) {
        self.record_journal_fmt(|| format!("cue:{cue}"));
        let _ = dev.play_cue(cue);
        self.refresh_clock();
    }

    pub(super) fn read(&mut self, dev: &mut dyn VehicleHardware, line: &str) -> bool {
        dev.read_input(line).unwrap_or(false)
    }

    /// A read whose failure is a distinct outcome: lock actuation verifies
    /// nothing when the sensor cannot be read.
    pub(super) fn read_opt(&mut self, dev: &mut dyn VehicleHardware, line: &str) -> Option<bool> {
        dev.read_input(line).ok()
    }

    // -------------------------------------------------------------------- start

    /// Start the service. Reads settings through the broker's state-ready
    /// barrier: the first `State.get(settings)` is only attempted once the
    /// broker reports the settings capability seeded, so the service can
    /// never observe an unseeded settings state. Returns the number of seeded
    /// settings fields the broker reported, and `Err` when the barrier is not
    /// in place.
    pub fn start(
        &mut self,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) -> Result<u32, String> {
        log::info!("vehicle service starting");
        self.safety.coil_maybe_high = [true; 3];
        self.safety.pulse_inhibit_owned = true;
        self.reconcile_pulse_hold(bus, dev);
        let (ready, seeded) = bus.status()?;
        if !ready {
            // The socket is bound only after seeding, so this is unreachable in
            // a live broker — which is exactly the guarantee being asserted.
            return Err("broker settings capability not ready".to_string());
        }
        self.record_journal_fmt(|| format!("barrier:settings-ready seeded={seeded}"));
        // Read the saved FSM state *before* anything publishes over
        // `vehicle.state`, so the restore below has the value the previous
        // session left. It is read back from the bus rather than persisted
        // separately: `vehicle.state` is the single source of truth read by
        // the dashboard and uplink.
        let saved_state = bus
            .state_get(StateKey::Vehicle)
            .ok()
            .and_then(|h| field_text(&h, "state"));

        // Publish the state the restore is about to enter *before* slow
        // hardware bring-up so the app sees the scooter over BLE as early as
        // possible. Defaults to `stand-by` when nothing was persisted; the
        // publish at the end of `start` reports what the machine actually
        // settled in.
        {
            let early = saved_state
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(VehicleState::Standby.wire());
            self.record_journal_fmt(|| format!("bus:vehicle.state={early} (early)"));
            let _ = bus.state_push(
                StateKey::Vehicle,
                &[("state".into(), Val::Text(early.to_string()))],
            );
        }
        // Seed the observed keycard fields so an `authentication=passed` (and
        // `tap`) already on the bus is not replayed as a fresh tap by the
        // first `pump`. State only — nothing is dispatched here.
        if let Ok(h) = bus.state_get(StateKey::Keycard) {
            if let Some(v) = field_text(&h, "authentication") {
                self.seen.insert("keycard:authentication".into(), v);
            }
            if let Some(v) = field_text(&h, "tap") {
                self.seen.insert("keycard:tap".into(), v);
            }
        }
        self.load_settings(bus);
        // The 120 s boot failsafe is armed before the gate resolver and stays
        // armed independently of the 30 s count wait and any later rail
        // transitions.
        let failsafe_at = self.now + T_USB0_FAILSAFE;
        self.usb0.failsafe_at = Some(failsafe_at);
        self.record_journal_fmt(|| format!("timer:usb0-failsafe={failsafe_at}"));
        self.resolve_usb0_from_policy(bus, dev);

        // Re-seed the handlebar latch from the raw sensor, then publish
        // initial sensor states.
        self.resync_handlebar_latch(bus, dev);
        self.publish_initial_sensors(bus, dev);

        // Engage the engine brake so the motor stays disabled in every
        // non-drive state.
        self.write_output_faulted(bus, dev, OUT_ENGINE_BRAKE, true);

        // Boot restore of an in-flight DBC update: read the flag/status before
        // anything else claims the dashboard rail.
        self.restore_dbc_update(bus, dev);

        // Pre-init rail seeding, between the DBC flag read above (whose value
        // it consumes) and stand-by's own cut.
        self.seed_boot_rails(saved_state.as_deref(), bus, dev);

        // Land in initial stand-by with no prior state.
        self.enter_standby(None, bus, dev);
        self.publish_state(bus);

        // Clear all vehicle-owned faults after re-requesting GPIO lines, before
        // state restoration, so any fault raised during restore survives boot.
        for code in [
            FAULT_STEERING_UNLOCK_FAILED,
            FAULT_SEATBOX_LOCK_OUTPUT,
            FAULT_ECU_HELD_UNPOWERED,
            FAULT_STATE_RESTORE_REFUSED,
        ] {
            let _ = bus.fault_clear(FAULT_GROUP, &code.to_string());
        }

        // Restore the saved FSM state now that hardware is initialized and the
        // machine has landed in stand-by. A restore that cannot happen is not a
        // startup failure — see `restore_fsm_state`.
        self.restore_fsm_state(saved_state.as_deref(), bus, dev);

        // `shutting-down` is not restored by the call above; it is handed over
        // here after restore. Entering the state arms the shutdown timeout and
        // queues the clean DBC poweroff exactly as a normal lock does, so the
        // power cut finishes instead of leaving a vehicle that never shuts down.
        if saved_state.as_deref() == Some(VehicleState::ShuttingDown.wire()) {
            self.force_state(VehicleState::ShuttingDown, bus, dev);
        }

        // Cue the lights for the state the machine actually reached, never the
        // one the bus remembered. A refused restore leaves the machine in
        // stand-by; cueing from the saved state there would light a pattern
        // with nothing downstream to turn it off again.
        match self.state {
            VehicleState::ReadyToDrive | VehicleState::Parked => {
                let (l, r) = self.brake_states(dev);
                self.cue(dev, CUE_STANDBY_TO_PARKED_BRAKE_OFF);
                if self.state == VehicleState::ReadyToDrive {
                    self.cue(dev, CUE_PARKED_TO_DRIVE);
                }
                if l || r {
                    self.cue(dev, CUE_BRAKE_OFF_TO_ON);
                }
            }
            _ => {}
        }

        // The final publish reports what the restore and the handover settled
        // in; the early one above exists only so BLE sees the scooter sooner.
        self.publish_state(bus);
        crate::nav::startup(bus);
        self.boot_led_ready(dev);
        Ok(seeded)
    }

    /// Graceful stop: tear down everything owned by this process.
    ///
    /// The binary calls this after its SIGTERM/SIGINT flag is seen. Everything
    /// here is also correct if the loop is simply being torn down:
    ///
    /// * the blinker stops (cue 9) and its tick is dropped;
    /// * every timer is disarmed — a stale deadline must not fire after a
    ///   restart into a fresh process with its own clock;
    /// * the handlebar/seatbox solenoids are coasted low, so an s6 stop during a
    ///   1.1 s lock pulse cannot leave the coil energized;
    /// * the PWM LEDs go to cue 0 **and** the channels are deactivated so a
    ///   still-running kernel cue cannot keep its duty latched;
    /// * the DBC LP5562 mirror is written dark, because the chip latches its
    ///   last frame;
    /// * the usb0 boot failsafe and gate resolver are cancelled, so nothing
    ///   raises the link after the service is gone.
    pub fn stop(&mut self, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        self.record_journal("service:stop");
        // Durable counter checkpoint + `trip:ready=0` before anything else.
        self.blinker.ring_override = None;
        self.blinker_off(dev, bus);
        self.dbc_led_stop(dev);
        // A mirror that was armed has already written its 0; an armed blinker
        // setting with no run has no frame to undo.

        // Every timer field is a deadline that belongs to this process.
        self.park_debounce_at = None;
        self.shutdown_at = None;
        self.waiting_seatbox_at = None;
        self.auto_standby_at = None;
        self.seatbox_pulse_off_at = None;
        self.steering.coast_at = None;
        self.steering.lock_window_at = None;
        self.steering.lock_verify_at = None;
        self.steering.unlock_at = None;
        self.hibernation.initial_at = None;
        self.hibernation.confirm_at = None;
        self.hibernation.force_at = None;
        self.hibernation.final_at = None;
        self.usb0.resolve_at = None;
        self.usb0.hard_deadline = None;
        self.usb0.failsafe_at = None;
        self.dbc_ota.watchdog_at = None;
        self.dbc_ota.dashboard_cut_at = None;
        self.blinker.tick_at = None;
        self.blinker.dbc_led_at = None;
        self.blinker.boot_led_off_at = None;

        // Coils are outputs, not timers: drive them low explicitly.
        self.write_output(dev, OUT_SEATBOX_LOCK, false);
        self.write_output(dev, OUT_HANDLEBAR_LOCK_CLOSE, false);
        self.write_output(dev, OUT_HANDLEBAR_LOCK_OPEN, false);

        self.reconcile_pulse_hold(bus, dev);

        // All-off frame, then deactivate the channels behind it.
        self.cue(dev, CUE_ALL_OFF);
        dev.leds_off();

        // The DBC chip has no reset-on-close: dark it explicitly.
        let _ = dev.set_dbc_led("off", 0);
        // Durable shutdown may wait on storage only after all coils are off.
        self.trip.stop(&mut TripBus(bus));
        self.trip.flush();
    }

    /// Pre-init rail seeding.
    ///
    /// Picks the two power rails' initial values from the state left by the
    /// previous session before stand-by's cut, so a restart into a state whose
    /// entry action touches no rail (`hop-on`, `hop-on-learning`) preserves
    /// the previous rails instead of dropping to boot defaults. Both rails are
    /// written on every boot so an absent saved state or `shutting-down`
    /// handover starts low.
    fn seed_boot_rails(
        &mut self,
        saved: Option<&str>,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) {
        // ReadyToDrive, Parked, HopOn, and HopOnLearning seed high; all other
        // states (including empty, shutting-down, updating, or invalid strings)
        // seed low.
        let powered = matches!(
            saved.and_then(VehicleState::from_restorable_wire),
            Some(
                VehicleState::ReadyToDrive
                    | VehicleState::Parked
                    | VehicleState::HopOn
                    | VehicleState::HopOnLearning
            )
        );

        // An absent `dashboard:power` field reads as `false`, not the
        // state-derived fallback; only a failed read falls back. Either answer
        // is overridden to `true` while a DBC update is in flight so the rail
        // stays held and `enter_standby`'s cut is refused by `set_power`.
        let dashboard = match bus.state_get(StateKey::Vehicle) {
            Ok(h) => field_text(&h, "dashboard:power")
                .map(|v| v == "on")
                .unwrap_or(false),
            Err(_) => powered,
        } || self.dbc_ota.updating;

        // Dashboard first, then the engine; the ppp link follows the dashboard
        // rail inside `set_power`.
        self.set_power(bus, dev, OUT_DASHBOARD_POWER, dashboard);
        self.set_power(bus, dev, OUT_ENGINE_POWER, powered);
    }

    /// Restore the saved FSM state after hardware init and initial stand-by.
    ///
    /// It reports nothing to its caller **on purpose**: a restore failure must
    /// not abort `start()`, which would cause a supervisor restart loop on an
    /// unlocked, powered-up vehicle. There is also nothing to abort for, since
    /// the state is committed before the entry action runs.
    fn restore_fsm_state(
        &mut self,
        saved: Option<&str>,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) {
        // Nothing persisted: fresh boot or post-hibernation cold start. Stay in
        // the initial stand-by state.
        let Some(saved) = saved.filter(|s| !s.is_empty()) else {
            return;
        };

        // `shutting-down` is not refused, it is handed over: `start()` restores
        // it further down so the shutdown timeout finishes normally.
        if saved == VehicleState::ShuttingDown.wire() {
            return;
        }

        // `updating`, a typo, or a value from a future release — anything
        // outside [`VehicleState::from_restorable_wire`] is refused rather than
        // handed to the machine, which would otherwise reject it identically on
        // every restart.
        let Some(target) = VehicleState::from_restorable_wire(saved) else {
            self.decline_restore(
                &format!(
                    "saved state {saved:?} is not a state this vehicle can restore, forced to stand-by"
                ),
                bus,
                dev,
            );
            return;
        };

        // A marker naming this exact state means the last attempt at it never ran
        // to a conclusion. Losing the error return covers every way the entry can
        // return an error; it does not cover a panic inside an entry action, an
        // OOM kill, a hardware call that never returns or a watchdog reset, where
        // the process dies before any recovery code runs and the bus still names
        // the state that killed it.
        let attempt = bus
            .state_get(StateKey::Vehicle)
            .ok()
            .and_then(|h| field_text(&h, F_RESTORE_ATTEMPT));
        if attempt.as_deref() == Some(saved) {
            self.clear_restore_attempt(bus);
            self.decline_restore(
                &format!(
                    "restore of saved state {saved:?} was already interrupted once, forced to stand-by"
                ),
                bus,
                dev,
            );
            return;
        }

        self.log_info(&format!("restore:{saved}"));
        self.set_restore_attempt(bus, saved);
        self.force_state(target, bus, dev);

        // Reached on success and on a handled failure alike: both mean the
        // restore ran to a conclusion, which is exactly what the marker asks.
        self.clear_restore_attempt(bus);
    }

    /// Record the state a restore is about to enter so a restart can tell "we
    /// died trying this" from "we have not tried yet".
    ///
    /// The marker's lifetime is bounded by explicitly clearing it on the
    /// conclusion of any restore, on a refusal, and on the clean-shutdown path
    /// (`enter_shutting_down`), so a marker can never outlive the power session
    /// that wrote it.
    fn set_restore_attempt(&mut self, bus: &mut dyn Bus, state: &str) {
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[(F_RESTORE_ATTEMPT.to_string(), Val::Text(state.to_string()))],
        );
    }

    /// Drop the restore marker once a restore finishes or on a clean shutdown.
    pub(super) fn clear_restore_attempt(&mut self, bus: &mut dyn Bus) {
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[(F_RESTORE_ATTEMPT.to_string(), Val::Absent)],
        );
    }

    /// Refuse a saved state and leave the machine in stand-by. `description`
    /// names the specific refusal; it is logged and shown to the rider, so it
    /// reads as a statement about the vehicle rather than about this function.
    fn decline_restore(
        &mut self,
        description: &str,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) {
        self.log_info(&format!("restore:declined {description}"));

        // Assert motor-safe outputs: brake before power cut, matching the
        // ordering used in `enter_parked` and `enter_shutting_down`.
        // When steering is unlocked (and service-mode override is off), keep
        // the ECU powered with the brake asserted so fresh stopped-motion
        // proof can arrive during the bounded 60 s steering-lock window, then
        // let `finish_engine_poweroff()` cut engine power once locking ends.
        let need_lock = !self.settings.handlebar_unlocked_override
            && self.read_opt(dev, IN_HANDLEBAR_LOCK_SENSOR) == Some(true);
        self.safety.pending_engine_poweroff = need_lock;
        if !self.write_output_faulted(bus, dev, OUT_ENGINE_BRAKE, true) {
            self.safety.pending_engine_poweroff = false;
        }
        if self.safety.pending_engine_poweroff && !self.set_power(bus, dev, OUT_ENGINE_POWER, true)
        {
            self.safety.pending_engine_poweroff = false;
        }
        if !self.safety.pending_engine_poweroff {
            self.set_power(bus, dev, OUT_ENGINE_POWER, false);
        }

        if self.settings.handlebar_unlocked_override {
            self.log_info("service-mode: skipping handlebar lock after declined restore");
        } else if self.safety.pending_engine_poweroff {
            self.log_info("handlebar:lock (declined restore left the steering unlocked)");
            self.lock_handlebar(bus, dev);
        }

        // Raised last, once the machine has settled in stand-by and the outputs
        // have been asserted, so nothing on the way clears it. Nothing clears it
        // within the power session either, and that is the honest lifetime: the
        // dashboard polls `vehicle:fault` every 5 s and needs roughly 8 s from
        // power-on, so the transition that would clear it is the same one that
        // powers the dashboard.
        let _ = bus.fault_raise(FAULT_GROUP, &FAULT_STATE_RESTORE_REFUSED.to_string());
    }

    fn publish_initial_sensors(&mut self, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        let brake_left = self.read(dev, IN_BRAKE_LEFT);
        let brake_right = self.read(dev, IN_BRAKE_RIGHT);
        let kickstand_down = self.read(dev, IN_KICKSTAND);
        let seatbox_closed = self.read(dev, IN_SEATBOX_LOCK_SENSOR);
        let handlebar_unlocked = self.read(dev, IN_HANDLEBAR_LOCK_SENSOR);
        let handlebar_in_place = self.read(dev, IN_HANDLEBAR_POSITION);
        let main_power = self.read(dev, IN_48V_DETECT);

        let fields = vec![
            (
                "brake:left".to_string(),
                Val::Text(on_off(brake_left).into()),
            ),
            (
                "brake:right".to_string(),
                Val::Text(on_off(brake_right).into()),
            ),
            (
                "kickstand".to_string(),
                Val::Text(if kickstand_down { "down" } else { "up" }.into()),
            ),
            (
                "seatbox:lock".to_string(),
                Val::Text(if seatbox_closed { "closed" } else { "open" }.into()),
            ),
            (
                "handlebar:lock-sensor".to_string(),
                Val::Text(
                    if handlebar_unlocked {
                        "unlocked"
                    } else {
                        "locked"
                    }
                    .into(),
                ),
            ),
            (
                "handlebar:position".to_string(),
                Val::Text(
                    if handlebar_in_place {
                        "on-place"
                    } else {
                        "off-place"
                    }
                    .into(),
                ),
            ),
            (
                "main-power".to_string(),
                Val::Text(on_off(main_power).into()),
            ),
        ];
        for (k, v) in &fields {
            self.seen.insert(format!("vehicle:{k}"), v.to_string());
        }
        self.record_journal("bus:vehicle.sensors=initial");
        let _ = bus.state_push(StateKey::Vehicle, &fields);

        self.record_journal("bus:vehicle.handlebar.lock-state=latched");
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[(
                "handlebar:lock-state".into(),
                Val::Text(
                    if self.steering.latched_locked {
                        "locked"
                    } else {
                        "unlocked"
                    }
                    .into(),
                ),
            )],
        );
    }

    // ------------------------------------------------------------------- timers

    /// Fire every timer due at or before `now`, in deadline order.
    #[cfg(any(test, feature = "test-support"))]
    pub fn advance_to(&mut self, now: u64, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        if self.realtime {
            self.advance_realtime(bus, dev);
            return;
        }
        while let Some(due) = self.next_deadline() {
            if due > now {
                break;
            }
            self.now = due;
            self.fire(due, bus, dev);
        }
        self.now = self.now.max(now);
        self.advance_trip(bus);
        self.reconcile_pulse_hold(bus, dev);
        self.finish_engine_poweroff(bus, dev);
    }

    /// Production: expire each existing timer once at the current monotonic
    /// time. Periodic work schedules from now, never from an obsolete deadline.
    pub fn advance_realtime(&mut self, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        self.refresh_clock();
        if self.safety.lock_close_active && !self.steering_close_allowed(dev) {
            self.cancel_unsafe_close(dev);
        }
        while let Some(due) = self.next_deadline() {
            if due > self.now {
                break;
            }
            self.fire(due, bus, dev);
            self.refresh_clock();
        }
        self.reconcile_pulse_hold(bus, dev);
        self.finish_engine_poweroff(bus, dev);
        // Optional trip work runs in `pump`, never in the timer/coil pass.
    }

    pub(super) fn pump_trip(
        &mut self,
        bus: &mut dyn Bus,
        dirty: Option<&BTreeSet<StateKey>>,
        dirty_queues: Option<&BTreeSet<String>>,
    ) {
        if self.now < self.trip_work_at {
            return;
        }
        let wall = self.wall_ms() as i64;
        let mono = self.now;
        let result = if !self.trip.started() {
            self.trip.start(wall, mono, &mut TripBus(bus))
        } else {
            self.trip.advance_to(wall, mono, &mut TripBus(bus));
            self.trip.pump_dirty(&mut TripBus(bus), dirty, dirty_queues)
        };
        match result {
            Ok(()) => self.trip_work_failed = false,
            Err(error) => {
                self.trip_work_at = self.now.saturating_add(1_000);
                if !self.trip_work_failed {
                    log::warn!("trip work deferred; retrying after 1 s: {error}");
                }
                self.trip_work_failed = true;
            }
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    fn advance_trip(&mut self, bus: &mut dyn Bus) {
        let wall = self.wall_ms() as i64;
        let mono = self.now;
        if !self.trip.started() {
            if let Err(e) = self.trip.start(wall, mono, &mut TripBus(bus)) {
                log::warn!("trip: start: {e}");
            }
        } else {
            self.trip.advance_to(wall, mono, &mut TripBus(bus));
        }
    }

    fn fire(&mut self, due: u64, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        if self.seatbox_pulse_off_at == Some(due) {
            self.seatbox_pulse_off_at = None;
            self.write_output(dev, OUT_SEATBOX_LOCK, false);
        }
        if self.steering.coast_at == Some(due) {
            self.steering.coast_at = None;
            self.write_output(dev, OUT_HANDLEBAR_LOCK_CLOSE, false);
            self.write_output(dev, OUT_HANDLEBAR_LOCK_OPEN, false);
        }
        if self.steering.lock_window_at == Some(due) {
            self.cancel_handlebar_lock();
            self.log_refusal("handlebar:lock window expired (position/motion proof unavailable)");
        }
        if self.steering.lock_verify_at == Some(due) {
            self.steering.lock_verify_at = None;
            self.verify_handlebar_lock(bus, dev);
        }
        if self.steering.unlock_at == Some(due) {
            self.steering.unlock_at = None;
            self.verify_handlebar_unlock(bus, dev);
        }
        self.fire_gestures(due, bus);
        if self.blinker.tick_at == Some(due) {
            self.blinker.tick_at = None;
            if self.blinker.blinker != Blinker::Off {
                let cue = match self.blinker.blinker {
                    Blinker::Left => CUE_BLINK_LEFT,
                    Blinker::Right => CUE_BLINK_RIGHT,
                    Blinker::Both => CUE_BLINK_BOTH,
                    Blinker::Off => CUE_BLINK_NONE,
                };
                // Keep replays on the original phase grid so the DBC mirror
                // and the dashboard anchor stay aligned with the hardware.
                self.cue(dev, cue);
                self.blinker.tick_at = Some(next_blinker_replay_ms(
                    due,
                    self.now,
                    self.cfg.blinker_cycle_ms,
                ));
            }
        }
        if self.blinker.dbc_led_at == Some(due) {
            self.blinker.dbc_led_at = None;
            if self.blinker.dbc_led_run && self.blinker.blinker != Blinker::Off {
                let brightness = self.dbc_led_brightness();
                if self.blinker.dbc_led_last != Some(brightness) {
                    self.dbc_led_write(dev, brightness);
                }
                self.refresh_clock();
                self.blinker.dbc_led_at = Some(self.now + T_DBC_LED_SAMPLE);
            } else {
                self.blinker.dbc_led_run = false;
            }
        }
        if self.blinker.ring_next_deadline() == Some(due) {
            self.ring_led_tick(dev);
        }
        if self.blinker.boot_led_off_at == Some(due) {
            self.blinker.boot_led_off_at = None;
            if self.blinker.ring_override.is_none()
                && !(self.blinker.dbc_led_run && self.blinker.blinker != Blinker::Off)
            {
                self.write_dbc_led_hw(dev, "off", 0);
            }
        }
        if self.park_debounce_at == Some(due) {
            self.park_debounce_at = None;
            // Re-read the line: a kickstand flipped back up cancels the park.
            let still_down = self.read(dev, IN_KICKSTAND);
            if still_down {
                self.record_journal("park-debounce:confirmed down");
                self.dispatch(Event::KickstandDown, bus, dev);
            } else {
                self.record_journal("park-debounce:cancelled (kickstand is up)");
            }
        }
        if self.shutdown_at == Some(due) {
            self.shutdown_at = None;
            self.reconcile_pulse_hold(bus, dev);
            self.finish_engine_poweroff(bus, dev);
            if self.hibernation.request && self.safety.pending_engine_poweroff {
                // Cut DBC power at the normal shutdown timeout even when
                // hibernation still waits for the steering-lock window and ECU
                // poweroff before handing off to `scootie-pm`.
                if self.dbc_ota.poweroff_sent {
                    self.dbc_ota.poweroff_sent = false;
                    self.set_power(bus, dev, OUT_DASHBOARD_POWER, false);
                }
                self.shutdown_at = Some(self.now + 100);
            } else {
                self.dispatch(Event::ShutdownTimeout, bus, dev);
            }
        }
        if self.waiting_seatbox_at == Some(due) {
            self.waiting_seatbox_at = None;
            self.dispatch(Event::WaitingSeatboxTimeout, bus, dev);
        }
        if self.auto_standby_at == Some(due) {
            self.auto_standby_at = None;
            self.dispatch(Event::AutoStandbyTimeout, bus, dev);
        }
        if self.hibernation.initial_at == Some(due) {
            self.hibernation.initial_at = None;
            self.dispatch(Event::HibernationInitialTimeout, bus, dev);
        }
        if self.hibernation.confirm_at == Some(due) {
            self.hibernation.confirm_at = None;
            self.dispatch(Event::HibernationConfirmTimeout, bus, dev);
        }
        if self.hibernation.force_at == Some(due) {
            self.hibernation.force_at = None;
            // Guarded on the brakes in the FSM, so a force expiry with the
            // levers released is a no-op and the confirm window runs on.
            self.dispatch(Event::HibernationForceTimeout, bus, dev);
        }
        if self.hibernation.final_at == Some(due) {
            self.hibernation.final_at = None;
            self.dispatch(Event::HibernationFinalTimeout, bus, dev);
        }
        if self.dbc_ota.watchdog_at == Some(due) {
            self.dbc_ota.watchdog_at = None;
            self.record_journal("dbc-watchdog: expired");
            self.on_dbc_watchdog_expired(bus);
        }
        if self.dbc_ota.dashboard_cut_at == Some(due) {
            self.dbc_ota.dashboard_cut_at = None;
            self.record_journal("dashboard-cut: fired (deferred)");
            self.set_power(bus, dev, OUT_DASHBOARD_POWER, false);
        }
        if self.usb0.failsafe_at == Some(due) {
            self.usb0.failsafe_at = None;
            self.on_usb0_failsafe(bus, dev);
        }
        if self.usb0.resolve_at == Some(due) {
            self.usb0.resolve_at = None;
            let gate = self.usb0_gate_state();
            if gate != Usb0Gate::Unknown {
                self.apply_usb0_gate(bus, dev, gate);
            } else if self
                .usb0
                .hard_deadline
                .map(|d| self.now >= d)
                .unwrap_or(false)
            {
                self.record_journal("usb0:counts never appeared, opening the gate");
                self.apply_usb0_gate(bus, dev, Usb0Gate::Open);
            } else {
                self.usb0.resolve_at = Some(self.now + self.cfg.usb0_gate_poll_ms);
            }
        }
    }
}

pub(super) fn on_off(v: bool) -> &'static str {
    if v {
        "on"
    } else {
        "off"
    }
}

/// Remove every `power:inhibits` member whose `who` is `who` (the shared
/// `who[:type]` grammar). The producer may have written the plain block form or
/// an explicit `:block`; removing by `who` covers both, and a member this
/// service did not author is never touched under a different identity.
pub(super) fn remove_inhibitors_by_who(bus: &mut dyn Bus, who: &str) {
    let Ok(members) = bus.set_all(SET_POWER_INHIBITS) else {
        return;
    };
    for member in members.iter().filter(|m| inhibitor_who(m) == who) {
        let _ = bus.set_remove(SET_POWER_INHIBITS, member);
    }
}

#[cfg(test)]
#[path = "../../tests/unit/service.rs"]
mod tests;
