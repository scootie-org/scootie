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

use blinker::Blinker;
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

pub struct Service {
    cfg: ServiceConfig,
    now: u64,
    realtime: bool,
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

    state: VehicleState,
    dashboard_ready: bool,
    handlebar_unlocked: bool,
    handlebar_latched_locked: bool,

    // settings (never read before the broker's state-ready barrier)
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

    // usb0 gate
    usb0_gate: Usb0Gate,
    usb0_resolve_at: Option<u64>,
    usb0_hard_deadline: Option<u64>,
    /// The boot failsafe (`T_USB0_FAILSAFE` after `start`): fires unless a
    /// gate decision has been recorded on the bus by then.
    usb0_failsafe_at: Option<u64>,
    keycard_master_count: Option<i64>,
    keycard_authorized_count: Option<i64>,

    // shutdown bookkeeping
    dbc_poweroff_sent: bool,
    pending_unlock: bool,

    // Hibernation: `scooter.brake-hibernation` setting and request flags.
    // `physical_hibernation_request` is only ever set by the brake-hold
    // confirm; a PM-originated preparation leaves it false so the vehicle does
    // not overwrite pm's own timed intent at standby.
    brake_hibernation_enabled: bool,
    hibernation_request: bool,
    physical_hibernation_request: bool,

    // OTA / DBC-update seam: `vehicle.dbc-updating` flag, two-timeout watchdog,
    // and whether a DBC OTA heartbeat has been seen.
    dbc_updating: bool,
    dbc_heartbeat_seen: bool,
    dbc_watchdog_at: Option<u64>,
    /// The watchdog's dashboard cut is scheduled rather than synchronous: this
    /// stores the deadline it fires at.
    dashboard_cut_at: Option<u64>,

    // park debounce
    rtd_entry_ms: Option<u64>,
    park_debounce_at: Option<u64>,

    // timers
    shutdown_at: Option<u64>,
    waiting_seatbox_at: Option<u64>,
    auto_standby_at: Option<u64>,
    seatbox_pulse_off_at: Option<u64>,
    handlebar_coast_at: Option<u64>,
    /// The steering lock's 60 s positioning window: armed when the bars are out
    /// of the detent, cancelled when they arrive.
    handlebar_lock_window_at: Option<u64>,
    /// The sensor-verification deadline of the current lock attempt.
    handlebar_lock_verify_at: Option<u64>,
    handlebar_lock_attempts: u32,
    /// Hop-on's lock ownership: set when its positioning window confirms the
    /// lock, consumed on hop-on exit to release only what hop-on engaged.
    hop_on_lock_owned: bool,
    /// The unlock retry loop's next action (pulse or verify).
    handlebar_unlock_at: Option<u64>,
    handlebar_unlock_attempts: u32,
    /// The DBC LED sync flag (`scooter.dbc-blinker-led`): when enabled, mirrors
    /// the active blinker fade on the DBC's LP5562 via `dev.set_dbc_led`.
    dbc_blinker_led: bool,
    /// The loaded fade/cue set for the blinker mirror; empty on a host without
    /// `/usr/share/led-curves` (the square fallback then applies).
    led_curves: led_curves::CurveLibrary,
    /// `dashboard.menu-open` (scootie-ui): brake-lever taps navigate the menu,
    /// so the on-cue is suppressed while parked (see [`Service::input`]).
    menu_open: bool,
    /// The last published `ble.status`, for the disconnect edge detector.
    last_ble_status: Option<String>,
    /// A lock-on-BLE-disconnect countdown is armed.
    keyless_countdown_active: bool,
    /// Synthesized gesture state per input source.
    gestures: BTreeMap<String, Gesture>,
    /// The hibernation family's state-scoped timers: the silent hold, the
    /// awaiting-confirm window, the force window (both levers held) and the
    /// final confirm dwell. Each is armed on entry to its state and cleared on
    /// any transition out.
    hibernation_initial_at: Option<u64>,
    hibernation_confirm_at: Option<u64>,
    hibernation_force_at: Option<u64>,
    hibernation_final_at: Option<u64>,

    // blinker
    blinker: Blinker,
    blinker_start_ms: u64,
    blinker_tick_at: Option<u64>,
    /// A DBC mirror run is live. Captured when the blinker starts so a mid-run
    /// settings change does not start or stop the current run's writes.
    dbc_led_run: bool,
    /// The 30 Hz mirror sample deadline while a run is live.
    dbc_led_at: Option<u64>,
    /// The last brightness written in this run; the service writes only on
    /// change.
    dbc_led_last: Option<u8>,
    /// The run's colour: `blinker_green` for one side, `blinker_red` for both.
    dbc_led_color: &'static str,
    /// The fade behind the run's cue, resolved once at start.
    dbc_led_fade: Option<led_curves::Fade>,
    /// The missing-i²c warning is logged once, not per sample.
    dbc_led_warned: bool,

    // keycard tap sequence
    keycard_taps: u32,
    keycard_last_tap_ms: u64,
    /// Whether any tap has occurred yet (`now == 0` is a valid timestamp on a
    /// virtual clock, so `keycard_last_tap_ms == 0` cannot be a sentinel).
    keycard_tapped: bool,

    // watcher diffs (the hash-watcher's "already delivered" memory)
    seen: BTreeMap<String, String>,

    /// Ordered, human-readable record of everything the service *did* — device
    /// writes, bus publishes, transitions. It makes ordering guarantees
    /// (such as driving GPIO before publishing bus state) observable from tests
    /// without a second clock.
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
            motion_sample: None,
            motion_source: None,
            motion_sequence: 0,
            pending_engine_poweroff: false,
            lock_close_active: false,
            hardware_ready: None,
            last_logged_refusal: None,
            pulse_inhibit_owned: false,
            pulse_permitted: false,
            coil_maybe_high: [false; 3],
            state: VehicleState::Standby,
            dashboard_ready: false,
            handlebar_unlocked: false,
            handlebar_latched_locked: true,
            auto_standby_seconds: AUTO_STANDBY_DEFAULT_S,
            open_seatbox_on_unlock: false,
            onboarding_completed: false,
            usb0_policy: "auto".to_string(),
            lock_on_ble_disconnect_seconds: 0,
            horn_enable_mode: "true".to_string(),
            horn_when_seatbox_open: false,
            handlebar_unlocked_override: false,
            usb0_gate: Usb0Gate::Unknown,
            usb0_resolve_at: None,
            usb0_hard_deadline: None,
            usb0_failsafe_at: None,
            keycard_master_count: None,
            keycard_authorized_count: None,
            dbc_poweroff_sent: false,
            pending_unlock: false,
            brake_hibernation_enabled: true,
            hibernation_request: false,
            physical_hibernation_request: false,
            dbc_updating: false,
            dbc_heartbeat_seen: false,
            dbc_watchdog_at: None,
            dashboard_cut_at: None,
            rtd_entry_ms: None,
            park_debounce_at: None,
            shutdown_at: None,
            waiting_seatbox_at: None,
            auto_standby_at: None,
            seatbox_pulse_off_at: None,
            handlebar_coast_at: None,
            handlebar_lock_window_at: None,
            handlebar_lock_verify_at: None,
            handlebar_lock_attempts: 0,
            hop_on_lock_owned: false,
            handlebar_unlock_at: None,
            handlebar_unlock_attempts: 0,
            dbc_blinker_led: false,
            led_curves: led_curves::CurveLibrary::default(),
            menu_open: false,
            last_ble_status: None,
            keyless_countdown_active: false,
            gestures: BTreeMap::new(),
            hibernation_initial_at: None,
            hibernation_confirm_at: None,
            hibernation_force_at: None,
            hibernation_final_at: None,
            blinker: Blinker::Off,
            blinker_start_ms: 0,
            blinker_tick_at: None,
            dbc_led_run: false,
            dbc_led_at: None,
            dbc_led_last: None,
            dbc_led_color: "blinker_green",
            dbc_led_fade: None,
            dbc_led_warned: false,
            keycard_taps: 0,
            keycard_last_tap_ms: 0,
            keycard_tapped: false,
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
            && self.handlebar_coast_at.is_none()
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
            self.handlebar_coast_at,
            self.handlebar_lock_window_at,
            self.handlebar_lock_verify_at,
            self.handlebar_unlock_at,
            self.hibernation_initial_at,
            self.hibernation_confirm_at,
            self.hibernation_force_at,
            self.hibernation_final_at,
            self.blinker_tick_at,
            self.dbc_led_at,
            self.usb0_resolve_at,
            self.usb0_failsafe_at,
            self.dbc_watchdog_at,
            self.dashboard_cut_at,
            gesture,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    // ------------------------------------------------------------------- output

    pub(super) fn note(&mut self, what: impl Into<String>) {
        let what = what.into();
        // Export operational decisions, not per-tick GPIO/cue/bus journals.
        if what.starts_with("handlebar:")
            || what.starts_with("seatbox pulse")
            || what.starts_with("steering pulse")
            || what.starts_with("drive refused:")
            || what.starts_with("restore:")
            || what.starts_with("service-mode:")
            || what.starts_with("update:")
            || what.starts_with("hibernate:")
        {
            if what.contains("failed")
                || what.contains("refused")
                || what.contains("cancelled")
                || what.contains("timed out")
                || what.contains("expired")
            {
                if self.last_logged_refusal.as_deref() != Some(what.as_str()) {
                    log::warn!("{what}");
                    self.last_logged_refusal = Some(what.clone());
                }
            } else {
                self.last_logged_refusal = None;
                log::info!("{what}");
            }
        }
        #[cfg(any(test, feature = "test-support"))]
        {
            const JOURNAL_CAP: usize = 4096;
            if self.journal.len() >= JOURNAL_CAP {
                self.journal.drain(..JOURNAL_CAP / 2);
            }
            self.journal.push(format!("{}@{}", what, self.now));
        }
    }

    pub(super) fn cue(&mut self, dev: &mut dyn VehicleHardware, cue: u8) {
        self.note(format!("cue:{cue}"));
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
        self.coil_maybe_high = [true; 3];
        self.pulse_inhibit_owned = true;
        self.reconcile_pulse_hold(bus, dev);
        let (ready, seeded) = bus.status()?;
        if !ready {
            // The socket is bound only after seeding, so this is unreachable in
            // a live broker — which is exactly the guarantee being asserted.
            return Err("broker settings capability not ready".to_string());
        }
        self.note(format!("barrier:settings-ready seeded={seeded}"));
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
            self.note(format!("bus:vehicle.state={early} (early)"));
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
        self.usb0_failsafe_at = Some(self.now + T_USB0_FAILSAFE);
        self.note(format!(
            "timer:usb0-failsafe={}",
            self.now + T_USB0_FAILSAFE
        ));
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
            FAULT_STEERING_LOCK_NOT_CONFIRMED,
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
        self.note("service:stop");
        // Durable counter checkpoint + `trip:ready=0` before anything else.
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
        self.handlebar_coast_at = None;
        self.handlebar_lock_window_at = None;
        self.handlebar_lock_verify_at = None;
        self.handlebar_unlock_at = None;
        self.hibernation_initial_at = None;
        self.hibernation_confirm_at = None;
        self.hibernation_force_at = None;
        self.hibernation_final_at = None;
        self.usb0_resolve_at = None;
        self.usb0_hard_deadline = None;
        self.usb0_failsafe_at = None;
        self.dbc_watchdog_at = None;
        self.dashboard_cut_at = None;
        self.blinker_tick_at = None;
        self.dbc_led_at = None;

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
        } || self.dbc_updating;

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

        self.note(format!("restore:{saved}"));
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
        self.note(format!("restore:declined {description}"));

        // Assert motor-safe outputs: brake before power cut, matching the
        // ordering used in `enter_parked`. A declined restore means the machine
        // sits in stand-by while the GPIO initial values were picked for a
        // saved state that may well have been powered.
        self.write_output(dev, OUT_ENGINE_BRAKE, true);
        self.set_power(bus, dev, OUT_ENGINE_POWER, false);

        // `start()` entered stand-by with no prior state, so `enter_standby`'s
        // from-parked lock arm never ran; lock steering inline if the freshly
        // seeded sensor still reads unlocked.
        if self.handlebar_unlocked {
            self.note("handlebar:lock (declined restore left the steering unlocked)");
            self.pulse_handlebar_lock(bus, dev, true);
        }

        // Raised last, once the machine has settled in stand-by and the outputs
        // have been asserted, so nothing on the way clears it. Nothing clears it
        // within the power session either, and that is the honest lifetime: the
        // dashboard polls `vehicle:fault` every 5 s and needs roughly 8 s from
        // power-on, so the transition that would clear it is the same one that
        // powers the dashboard.
        let _ = bus.fault_raise(
            FAULT_GROUP,
            &FAULT_STATE_RESTORE_REFUSED.to_string(),
            description,
        );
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
        self.note("bus:vehicle.sensors=initial");
        let _ = bus.state_push(StateKey::Vehicle, &fields);

        self.note("bus:vehicle.handlebar.lock-state=latched");
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[(
                "handlebar:lock-state".into(),
                Val::Text(
                    if self.handlebar_latched_locked {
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
        if self.lock_close_active && !self.steering_close_allowed(dev) {
            self.cancel_unsafe_close(bus, dev);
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

    pub(super) fn pump_trip(&mut self, bus: &mut dyn Bus, dirty: Option<&BTreeSet<StateKey>>) {
        if self.now < self.trip_work_at {
            return;
        }
        let wall = self.wall_ms() as i64;
        let result = if !self.trip.started() {
            self.trip.start(wall, &mut TripBus(bus))
        } else {
            self.trip.advance_to(wall, &mut TripBus(bus));
            self.trip.pump_dirty(&mut TripBus(bus), dirty)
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
        if !self.trip.started() {
            if let Err(e) = self.trip.start(wall, &mut TripBus(bus)) {
                log::warn!("trip: start: {e}");
            }
        } else {
            self.trip.advance_to(wall, &mut TripBus(bus));
        }
    }

    fn fire(&mut self, due: u64, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        if self.seatbox_pulse_off_at == Some(due) {
            self.seatbox_pulse_off_at = None;
            self.write_output(dev, OUT_SEATBOX_LOCK, false);
        }
        if self.handlebar_coast_at == Some(due) {
            self.handlebar_coast_at = None;
            self.write_output(dev, OUT_HANDLEBAR_LOCK_CLOSE, false);
            self.write_output(dev, OUT_HANDLEBAR_LOCK_OPEN, false);
        }
        if self.handlebar_lock_window_at == Some(due) {
            self.cancel_handlebar_lock();
            let _ = bus.fault_raise(
                FAULT_GROUP,
                &FAULT_STEERING_LOCK_NOT_CONFIRMED.to_string(),
                "steering lock timed out: position or stopped proof unavailable",
            );
            self.note("handlebar:lock window expired (position/motion proof unavailable)");
        }
        if self.handlebar_lock_verify_at == Some(due) {
            self.handlebar_lock_verify_at = None;
            self.verify_handlebar_lock(bus, dev);
        }
        if self.handlebar_unlock_at == Some(due) {
            self.handlebar_unlock_at = None;
            self.verify_handlebar_unlock(bus, dev);
        }
        self.fire_gestures(due, bus);
        if self.blinker_tick_at == Some(due) {
            self.blinker_tick_at = None;
            if self.blinker != Blinker::Off {
                let cue = match self.blinker {
                    Blinker::Left => CUE_BLINK_LEFT,
                    Blinker::Right => CUE_BLINK_RIGHT,
                    Blinker::Both => CUE_BLINK_BOTH,
                    Blinker::Off => CUE_BLINK_NONE,
                };
                self.blinker_start_ms = self.now;
                self.cue(dev, cue);
                self.blinker_tick_at = Some(self.now + self.cfg.blinker_cycle_ms);
            }
        }
        if self.dbc_led_at == Some(due) {
            self.dbc_led_at = None;
            if self.dbc_led_run && self.blinker != Blinker::Off {
                let brightness = self.dbc_led_brightness();
                if self.dbc_led_last != Some(brightness) {
                    self.dbc_led_write(dev, brightness);
                }
                self.refresh_clock();
                self.dbc_led_at = Some(self.now + T_DBC_LED_SAMPLE);
            } else {
                self.dbc_led_run = false;
            }
        }
        if self.park_debounce_at == Some(due) {
            self.park_debounce_at = None;
            // Re-read the line: a kickstand flipped back up cancels the park.
            let still_down = self.read(dev, IN_KICKSTAND);
            if still_down {
                self.note("park-debounce:confirmed down");
                self.dispatch(Event::KickstandDown, bus, dev);
            } else {
                self.note("park-debounce:cancelled (kickstand is up)");
            }
        }
        if self.shutdown_at == Some(due) {
            self.shutdown_at = None;
            self.reconcile_pulse_hold(bus, dev);
            self.finish_engine_poweroff(bus, dev);
            if self.pending_engine_poweroff {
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
        if self.hibernation_initial_at == Some(due) {
            self.hibernation_initial_at = None;
            self.dispatch(Event::HibernationInitialTimeout, bus, dev);
        }
        if self.hibernation_confirm_at == Some(due) {
            self.hibernation_confirm_at = None;
            self.dispatch(Event::HibernationConfirmTimeout, bus, dev);
        }
        if self.hibernation_force_at == Some(due) {
            self.hibernation_force_at = None;
            // Guarded on the brakes in the FSM, so a force expiry with the
            // levers released is a no-op and the confirm window runs on.
            self.dispatch(Event::HibernationForceTimeout, bus, dev);
        }
        if self.hibernation_final_at == Some(due) {
            self.hibernation_final_at = None;
            self.dispatch(Event::HibernationFinalTimeout, bus, dev);
        }
        if self.dbc_watchdog_at == Some(due) {
            self.dbc_watchdog_at = None;
            self.note("dbc-watchdog: expired");
            self.on_dbc_watchdog_expired(bus);
        }
        if self.dashboard_cut_at == Some(due) {
            self.dashboard_cut_at = None;
            self.note("dashboard-cut: fired (deferred)");
            self.set_power(bus, dev, OUT_DASHBOARD_POWER, false);
        }
        if self.usb0_failsafe_at == Some(due) {
            self.usb0_failsafe_at = None;
            self.on_usb0_failsafe(bus, dev);
        }
        if self.usb0_resolve_at == Some(due) {
            self.usb0_resolve_at = None;
            let gate = self.usb0_gate_state();
            if gate != Usb0Gate::Unknown {
                self.apply_usb0_gate(bus, dev, gate);
            } else if self
                .usb0_hard_deadline
                .map(|d| self.now >= d)
                .unwrap_or(false)
            {
                self.note("usb0:counts never appeared, opening the gate");
                self.apply_usb0_gate(bus, dev, Usb0Gate::Open);
            } else {
                self.usb0_resolve_at = Some(self.now + self.cfg.usb0_gate_poll_ms);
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
