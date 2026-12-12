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

use std::collections::BTreeMap;
#[cfg(test)]
use std::path::Path;

use scootie_bus::broker::{field_text, Val};
use scootie_bus::client::Client;
use scootie_bus::state_keys_capnp::StateKey;
use scootie_bus::Origin;

use crate::consts::*;
use crate::device::VehicleHardware;
use crate::fsm::{self, Action, Event, GuardCtx};
use crate::led_curves;
use crate::trip::Trip;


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

/// The resolved usb0 gate (`core/usb0.go`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Usb0Gate {
    Unknown,
    Open,
    Closed,
}

impl Usb0Gate {
    pub fn wire(self) -> &'static str {
        match self {
            Usb0Gate::Unknown => "unknown",
            Usb0Gate::Open => "open",
            Usb0Gate::Closed => "closed",
        }
    }
}

/// The blinker switch position (`BlinkerState`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Blinker {
    Off,
    Left,
    Right,
    Both,
}

/// Per-source gesture state (`core/input_gestures.go`).
#[derive(Default)]
struct Gesture {
    pressed: bool,
    long_at: Option<u64>,
    hold_at: Option<u64>,
    long_fired: bool,
    hold_fired: bool,
    /// The most recent tap, still inside the double-tap window.
    last_tap_at: Option<u64>,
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
    work_cursor: usize,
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
    /// `scooter.lock-on-bluetooth-disconnect-seconds` (`lockOnBleDisconnectSeconds`).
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
    /// The watchdog's dashboard cut is scheduled, not synchronous
    /// (`redis_handlers.go:856`): the deadline it fires at.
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
    /// The steering lock's 60 s positioning window (`handlebarLockWindow`):
    /// armed when the bars are out of the detent, cancelled when they arrive.
    handlebar_lock_window_at: Option<u64>,
    /// The sensor-verification deadline of the current lock attempt.
    handlebar_lock_verify_at: Option<u64>,
    handlebar_lock_attempts: u32,
    /// Hop-on's lock ownership: set when its positioning window confirms the
    /// lock, consumed by `ExitHopOn` to release only what hop-on engaged.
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
    /// A lock-on-BLE-disconnect countdown is armed (`keylessCountdownActive`).
    keyless_countdown_active: bool,
    /// Synthesized gesture state per source (`input_gestures.go`).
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
    /// change (`lastBrightness`).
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
    /// writes, bus publishes, transitions. It exists to make ordering claims
    /// (BOT-03: GPIO before the state publish) observable from a scenario
    /// without a second clock.
    #[cfg(any(test, feature = "test-support"))]
    journal: Vec<String>,

    /// The folded trip counter (the trip-service removal was reversed; module `trip`).
    trip: Trip,
    trip_work_at: u64,
    trip_work_failed: bool,
}

/// Kernel monotonic milliseconds shared with evdev and ECU motion evidence.
pub fn monotonic_ms() -> u64 {
    let mut time: libc::timespec = unsafe { std::mem::zeroed() };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) } != 0 {
        panic!("CLOCK_MONOTONIC unavailable");
    }
    (time.tv_sec as u64).saturating_mul(1000) + time.tv_nsec as u64 / 1_000_000
}

fn boottime_ms() -> u64 {
    let mut time: libc::timespec = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut time) }, 0);
    time.tv_sec as u64 * 1000 + time.tv_nsec as u64 / 1_000_000
}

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
            work_cursor: 0,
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
        if self.realtime { self.now = self.now.max(monotonic_ms()); }
    }

    fn wall_ms(&self) -> u64 {
        if self.realtime {
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64).unwrap_or(0)
        } else { self.now }
    }

    pub fn hardware_setup_allowed(&self) -> bool {
        self.state != VehicleState::ReadyToDrive && self.handlebar_coast_at.is_none()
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

    fn note(&mut self, what: impl Into<String>) {
        let what = what.into();
        // Export operational decisions, not per-tick GPIO/cue/bus journals.
        if what.starts_with("handlebar:") || what.starts_with("seatbox pulse") ||
            what.starts_with("steering pulse") || what.starts_with("drive refused:") ||
            what.starts_with("restore:") || what.starts_with("service-mode:") ||
            what.starts_with("update:") || what.starts_with("hibernate:") {
            if what.contains("failed") || what.contains("refused") || what.contains("cancelled") || what.contains("timed out") || what.contains("expired") {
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

    fn write_output(&mut self, dev: &mut dyn VehicleHardware, line: &str, value: bool) -> bool {
        self.refresh_clock();
        // The invariant is at the common actuator boundary, including restore,
        // maintenance requests and every retry, rather than only FSM commands.
        if line == OUT_HANDLEBAR_LOCK_CLOSE && value && !self.steering_close_allowed(dev) {
            self.note("handlebar:close refused (ride, motion unknown/moving, or unsafe physical position)");
            return false;
        }
        let coil = [OUT_SEATBOX_LOCK, OUT_HANDLEBAR_LOCK_CLOSE, OUT_HANDLEBAR_LOCK_OPEN]
            .iter().position(|candidate| *candidate == line);
        if value {
            if let Some(index) = coil {
                if !self.pulse_permitted { return false; }
                self.pulse_permitted = false;
                self.coil_maybe_high[index] = true;
            }
        }
        self.note(format!("gpio:{line}={}", u8::from(value)));
        let value = if line == OUT_ENGINE_BRAKE && !dev.ready() { true } else { value };
        let ok = dev.write_output(line, value).is_ok();
        if coil.is_some() && ok && value { log::info!("actuator {line} pulse accepted"); }
        if let Some(index) = coil { if ok { self.coil_maybe_high[index] = value; } }
        if line == OUT_HANDLEBAR_LOCK_CLOSE && ok { self.lock_close_active = value; }
        self.refresh_clock(); // dwell starts after the completed GPIO operation
        ok
    }

    /// `writeOutputDeferredFault` (core/system.go:1750): a failed write to one
    /// of the three rider-relevant rails raises its fault code; a successful one
    /// clears it. Channels outside `outputFaultCodes` pass straight through.
    fn write_output_faulted(
        &mut self,
        bus: &mut Client,
        dev: &mut dyn VehicleHardware,
        line: &str,
        value: bool,
    ) -> bool {
        let ok = self.write_output(dev, line, value);
        match output_fault_code(line) {
            None => {}
            Some(code) => {
                if ok {
                    let _ = bus.fault_clear(FAULT_GROUP, &code.to_string());
                } else {
                    let _ = bus.fault_raise(
                        FAULT_GROUP,
                        &code.to_string(),
                        &format!("{line} output write failed"),
                    );
                }
            }
        }
        ok
    }

    fn cue(&mut self, dev: &mut dyn VehicleHardware, cue: u8) {
        self.note(format!("cue:{cue}"));
        let _ = dev.play_cue(cue);
        self.refresh_clock();
    }

    fn read(&mut self, dev: &mut dyn VehicleHardware, line: &str) -> bool {
        dev.read_input(line).unwrap_or(false)
    }

    /// A read whose failure is a distinct outcome: the lock actuation verifies
    /// nothing when the sensor cannot be read (`state_transitions.go:214`).
    fn read_opt(&mut self, dev: &mut dyn VehicleHardware, line: &str) -> Option<bool> {
        dev.read_input(line).ok()
    }

    // -------------------------------------------------------------------- start

    /// `service.Start()`. Reads settings through the broker's state-ready
    /// barrier: the first `State.get(settings)` is only attempted once the
    /// broker reports the settings capability seeded, so the service can
    /// never observe an unseeded settings state. Returns the number of seeded
    /// settings fields the broker reported, and `Err` when the barrier is not
    /// in place.
    pub fn start(
        &mut self,
        bus: &mut Client,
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
        // `system.go:220`: the saved FSM state is read *before* anything
        // publishes over `vehicle.state`, so the restore below has the value the
        // previous session left. It is read back from the bus rather than
        // persisted separately: `vehicle.state` is exactly the value the
        // dashboard and uplink read, and a second store would be a second thing
        // to keep in sync.
        let saved_state = bus
            .state_get(StateKey::Vehicle)
            .ok()
            .and_then(|h| field_text(&h, "state"));

        // `system.go:241-249`: publish the state the restore is about to enter
        // *before* the slow hardware bring-up, so the app sees the scooter over
        // BLE as early as possible. `stand-by` when nothing was persisted; the
        // publish at the end of `start` reports what the machine actually
        // settled in.
        {
            let early = saved_state
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(VehicleState::Standby.wire());
            self.note(format!("bus:vehicle.state={early} (early)"));
            let _ = bus.state_push(StateKey::Vehicle, &[("state".into(), Val::Text(early.to_string()))]);
        }
        // L4: seed the observed keycard fields so a `authentication=passed`
        // (and `tap`) already on the bus is not replayed as a fresh tap by the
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
        // The 120 s boot failsafe is armed before the gate resolver, and stays
        // armed independently of the 30 s count wait and every later rail
        // transition (the systemd timer it replaces was equally oblivious).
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

        // `system.go:563`: restore the saved FSM state now that hardware is
        // initialized and the machine has landed in stand-by. A restore that
        // cannot happen is not a startup failure — see `restore_fsm_state`.
        self.restore_fsm_state(saved_state.as_deref(), bus, dev);

        // `system.go:718-724`: `shutting-down` is not restored by the call
        // above; it is handed over here, after the restore. Entering the state
        // arms the shutdown timeout and queues the clean DBC poweroff exactly
        // as a normal lock does, so the power cut finishes instead of leaving a
        // vehicle that never shuts down.
        if saved_state.as_deref() == Some(VehicleState::ShuttingDown.wire()) {
            self.force_state(VehicleState::ShuttingDown, bus, dev);
        }

        // `system.go:686-715`: cue the lights for the state the machine actually
        // reached, never the one the bus remembered. A refused restore leaves
        // the machine in stand-by; cueing from the saved state there would light
        // a pattern with nothing downstream to turn it off again.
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

    /// Graceful stop (`cmd/vehicle-service/main.go:65` → `system.Shutdown()`,
    /// `core/system.go:2159-2178`): what the process owns is put back down.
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
    ///   raises the link after the service is gone (`stopUsb0GateResolver`,
    ///   `core/usb0.go:195`).
    pub fn stop(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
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
        self.trip.stop(bus);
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
        bus: &mut Client,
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

        // Dashboard first, then the engine (`system.go:479` / `:496`); the ppp
        // link follows the dashboard rail inside `set_power` (LNK-02).
        self.set_power(bus, dev, OUT_DASHBOARD_POWER, dashboard);
        self.set_power(bus, dev, OUT_ENGINE_POWER, powered);
    }

    /// `restoreFSMState` (`fsm_actions.go:161-213`), called after hardware init
    /// and after the machine has landed in stand-by.
    ///
    /// It reports nothing to its caller **on purpose**. A restore failure used to
    /// abort `Start()`, which the supervisor turned into a restart-read-fail-die
    /// loop on an unlocked, powered-up vehicle. There is also nothing to abort
    /// for: the state is committed before the entry action runs, so the machine
    /// is already where it is going by the time anything could come back.
    fn restore_fsm_state(
        &mut self,
        saved: Option<&str>,
        bus: &mut Client,
        dev: &mut dyn VehicleHardware,
    ) {
        // Nothing persisted: fresh boot or post-hibernation cold start. Stay in
        // the initial stand-by state.
        let Some(saved) = saved.filter(|s| !s.is_empty()) else {
            return;
        };

        // `shutting-down` is not refused, it is handed over: `Start()` restores
        // it further down, after the shutdown block, so the shutdown timeout
        // finishes normally.
        if saved == VehicleState::ShuttingDown.wire() {
            return;
        }

        // `updating`, a typo, a value from a future release — anything outside
        // `restorableStates` (`fsm_actions.go:150`) is refused rather than handed
        // to the machine, which would reject the unknown state identically on
        // every restart.
        let Some(target) = VehicleState::from_restorable_wire(saved) else {
            self.decline_restore(
                &format!("saved state {saved:?} is not a state this vehicle can restore, forced to stand-by"),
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
                &format!("restore of saved state {saved:?} was already interrupted once, forced to stand-by"),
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
    fn set_restore_attempt(&mut self, bus: &mut Client, state: &str) {
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[(F_RESTORE_ATTEMPT.to_string(), Val::Text(state.to_string()))],
        );
    }

    /// Drop the restore marker once a restore finishes or on a clean shutdown.
    fn clear_restore_attempt(&mut self, bus: &mut Client) {
        let _ = bus.state_push(StateKey::Vehicle, &[(F_RESTORE_ATTEMPT.to_string(), Val::Absent)]);
    }

    /// Force the machine into `target` with no event. Exits the current state
    /// up to the LCA and enters the target's ancestor chain so the `at-rest`
    /// parent's arm/cancel still fires when crossing the family boundary.
    fn force_state(
        &mut self,
        target: VehicleState,
        bus: &mut Client,
        dev: &mut dyn VehicleHardware,
    ) {
        let from = self.state;
        if from == target {
            // Setting the current state is a no-op: no exit, entry, or callback.
            return;
        }
        if from.in_at_rest_family() && !target.in_at_rest_family() {
            self.exit_at_rest(bus);
        }
        self.exit_state(from, bus, dev);
        self.state = target;
        if !from.in_at_rest_family() && target.in_at_rest_family() {
            self.enter_at_rest(bus);
        }
        self.enter_state(from, None, bus, dev);
        self.publish_state(bus);
        self.after_state_change(from, bus, dev);
    }

    /// Refuse a saved state and leave the machine in stand-by (`declineRestore`,
    /// `fsm_actions.go:224`). `description` names the specific refusal; it is
    /// logged, and it is what the rider sees, so it reads as a statement about
    /// the vehicle rather than about this function.
    fn decline_restore(
        &mut self,
        description: &str,
        bus: &mut Client,
        dev: &mut dyn VehicleHardware,
    ) {
        self.note(format!("restore:declined {description}"));

        // `assertMotorSafeOutputs`: brake before power cut, matching the ordering
        // `EnterParked` documents. A declined restore means the machine sits in
        // stand-by while the GPIO initial values were picked for a saved state
        // that may well have been powered.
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

    /// The `OnStateChange` tail (`fsm_actions.go:109-135`), shared by a normal
    /// dispatch and the boot restore's forced transition.
    fn after_state_change(
        &mut self,
        from: VehicleState,
        bus: &mut Client,
        dev: &mut dyn VehicleHardware,
    ) {
        // Reaching stand-by from shutting-down completes a hibernation — the
        // physical confirm submits its one `hibernate-manual` *after* stand-by is
        // published — and replays any unlock deferred during the committed
        // shutdown.
        if from == VehicleState::ShuttingDown && self.state == VehicleState::Standby {
            self.complete_hibernation_shutdown(bus);
            if self.pending_unlock {
                self.pending_unlock = false;
                self.note("fsm:replay pending unlock");
                self.dispatch(Event::Unlock, bus, dev);
            }
        }

        // `scooter:governor ondemand` — the CPU governor request on leaving
        // stand-by.
        if from == VehicleState::Standby && self.state != VehicleState::Standby {
            self.note("queue:scooter:governor=ondemand");
            let _ = bus.queue_send(Q_GOVERNOR, b"ondemand");
        }
    }

    /// `startUsb0GateResolver`: apply the gate now if the pairing counts are
    /// already known, otherwise poll for them up to the wait, then — on timeout
    /// — open the gate (a keycard-service that never published is exactly the
    /// case where locking the recovery path away is worst).
    fn resolve_usb0_from_policy(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        self.refresh_keycard_counts(bus);
        let gate = self.usb0_gate_state();
        if gate != Usb0Gate::Unknown {
            self.note(format!(
                "usb0:policy={} gate={}",
                self.usb0_policy,
                gate.wire()
            ));
            self.apply_usb0_gate(bus, dev, gate);
            return;
        }
        self.note(format!(
            "usb0:policy={} gate=unknown, waiting",
            self.usb0_policy
        ));
        self.usb0_resolve_at = Some(self.now + self.cfg.usb0_gate_poll_ms);
        self.usb0_hard_deadline = Some(self.now + self.cfg.usb0_gate_wait_ms);
    }

    /// `usb0GateState`: a non-`auto` policy means always-on; `auto` closes the
    /// gate (disabling `usb0` in standby) once onboarding is completed, or once
    /// legacy keycard pairing thresholds are met.
    fn usb0_gate_state(&self) -> Usb0Gate {
        if self.usb0_policy != "auto" {
            return Usb0Gate::Open;
        }
        if self.onboarding_completed {
            return Usb0Gate::Closed;
        }
        let (Some(master), Some(authorized)) =
            (self.keycard_master_count, self.keycard_authorized_count)
        else {
            return Usb0Gate::Unknown;
        };
        if master >= 1 && authorized >= 1 {
            return Usb0Gate::Closed;
        }
        if authorized >= 2 {
            return Usb0Gate::Closed;
        }
        Usb0Gate::Open
    }

    fn reapply_usb0_gate(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        let gate = self.usb0_gate_state();
        match gate {
            Usb0Gate::Open => {
                let _ = dev.set_usb0(true);
            }
            Usb0Gate::Closed => {
                let powered = bus
                    .state_get(StateKey::Vehicle)
                    .ok()
                    .and_then(|h| field_text(&h, "dashboard:power"))
                    .map(|v| v == "on")
                    .unwrap_or(false);
                let _ = dev.set_usb0(powered);
                self.usb0_resolve_at = None;
                self.usb0_hard_deadline = None;
            }
            Usb0Gate::Unknown => {}
        }
        self.record_usb0_gate(bus, gate);
    }

    /// `recordUsb0Gate`: an unresolved gate is deliberately never published —
    /// the boot failsafe reads the field's absence as "no decision yet". A
    /// repeated resolution of the same gate is not a new decision, so a rail
    /// transition re-notes nothing.
    fn record_usb0_gate(&mut self, bus: &mut Client, gate: Usb0Gate) {
        if gate == Usb0Gate::Unknown || self.usb0_gate == gate {
            return;
        }
        self.usb0_gate = gate;
        self.note(format!("bus:system.usb0-gate={}", gate.wire()));
        let _ = bus.state_push(
            StateKey::System,
            &[("usb0-gate".into(), Val::Text(gate.wire().into()))],
        );
    }

    /// `applyUsb0Gate`: drives the link, then records. A closed gate leaves the
    /// link alone — `set_power` owns it from there.
    fn apply_usb0_gate(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware, gate: Usb0Gate) {
        if gate == Usb0Gate::Open {
            self.note("usb0:link=up");
            let _ = dev.set_usb0(true);
        }
        self.record_usb0_gate(bus, gate);
        self.usb0_resolve_at = None;
        self.usb0_hard_deadline = None;
    }

    /// The boot failsafe. The recorded field on the bus — not the in-memory
    /// gate — is the authority: a decision recorded by any path (gate
    /// resolution, a rail transition, a previous writer) means the failsafe
    /// must stand down. Only a genuinely absent field raises the link.
    fn on_usb0_failsafe(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        let recorded = bus
            .state_get(StateKey::System)
            .ok()
            .and_then(|h| field_text(&h, "usb0-gate"))
            .filter(|v| !v.is_empty());
        if recorded.is_some() {
            self.note("usb0:failsafe cleared (gate already recorded)");
            return;
        }
        log::warn!("usb0: no gate decision 120 s after start; raising usb0 for recovery");
        self.note("usb0:FAILSAFE no gate decision, opening");
        // The failsafe concludes the resolution: left armed, the count wait
        // would open a second time at its own hard deadline.
        self.usb0_resolve_at = None;
        self.usb0_hard_deadline = None;
        self.apply_usb0_gate(bus, dev, Usb0Gate::Open);
    }

    fn refresh_keycard_counts(&mut self, bus: &mut Client) {
        if let Ok(h) = bus.state_get(StateKey::System) {
            if let Some(v) = field_text(&h, "keycard-master-count") {
                self.keycard_master_count = v.parse().ok();
            }
            if let Some(v) = field_text(&h, "keycard-authorized-count") {
                self.keycard_authorized_count = v.parse().ok();
            }
        }
    }

    fn load_settings(&mut self, bus: &mut Client) {
        let Ok(s) = bus.state_get(StateKey::Settings) else {
            return;
        };
        let mut seen = Vec::new();
        if let Some(v) = field_text(&s, S_AUTO_STANDBY) {
            if let Ok(secs) = v.parse::<u32>() {
                self.auto_standby_seconds = secs;
            }
            seen.push((S_AUTO_STANDBY, v));
        }
        if let Some(v) = field_text(&s, S_OPEN_SEATBOX_ON_UNLOCK) {
            self.open_seatbox_on_unlock = v == "true";
            seen.push((S_OPEN_SEATBOX_ON_UNLOCK, v));
        }
        if let Some(v) = field_text(&s, S_ONBOARDING_COMPLETED) {
            self.onboarding_completed = v == "true";
            seen.push((S_ONBOARDING_COMPLETED, v));
        }
        if let Some(v) = field_text(&s, S_USB0_POLICY) {
            self.usb0_policy = v.clone();
            seen.push((S_USB0_POLICY, v));
        }
        if let Some(v) = field_text(&s, S_BRAKE_HIBERNATION) {
            self.apply_brake_hibernation(&v);
            seen.push((S_BRAKE_HIBERNATION, v));
        }
        if let Some(v) = field_text(&s, S_LOCK_ON_BLE_DISCONNECT) {
            self.lock_on_ble_disconnect_seconds =
                v.parse::<i64>().map(clamp_lock_on_disconnect).unwrap_or(0);
            seen.push((S_LOCK_ON_BLE_DISCONNECT, v));
        }
        if let Some(v) = field_text(&s, S_HORN_ENABLE) {
            self.apply_horn_enable(&v);
            seen.push((S_HORN_ENABLE, v));
        }
        if let Some(v) = field_text(&s, S_HORN_SEATBOX_OPEN) {
            self.horn_when_seatbox_open = v == "true";
            seen.push((S_HORN_SEATBOX_OPEN, v));
        }
        if let Some(v) = field_text(&s, S_HANDLEBAR_UNLOCKED) {
            self.handlebar_unlocked_override = v == "true";
            seen.push((S_HANDLEBAR_UNLOCKED, v));
        }
        if let Some(v) = field_text(&s, S_DBC_BLINKER_LED) {
            self.dbc_blinker_led = v == "enabled";
            seen.push((S_DBC_BLINKER_LED, v));
        }
        for (k, v) in seen {
            self.seen.insert(k.to_string(), v);
        }
    }

    /// `handleSettingsUpdate("scooter.enable-horn")`: `true` / `false` /
    /// `in-drive`; anything else keeps the current mode (startup defaults to
    /// `true`).
    fn apply_horn_enable(&mut self, value: &str) {
        if matches!(value, "true" | "false" | "in-drive") {
            self.horn_enable_mode = value.to_string();
        }
    }

    /// `handleSettingsUpdate("scooter.brake-hibernation")` / the startup read
    /// (`core/system.go:252`): the value is the string enum `enabled` /
    /// `disabled`; an unknown value keeps the current decision (startup defaults
    /// to enabled).
    fn apply_brake_hibernation(&mut self, value: &str) {
        match value {
            "enabled" => self.brake_hibernation_enabled = true,
            "disabled" => self.brake_hibernation_enabled = false,
            _ => {}
        }
    }

    // ------------------------------------------------------------------ sensors

    fn resync_handlebar_latch(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        // Sensor true = unlocked; the latch stores locked.
        let unlocked = self.read(dev, IN_HANDLEBAR_LOCK_SENSOR);
        self.handlebar_unlocked = unlocked;
        self.set_handlebar_latch(bus, !unlocked);
    }

    fn publish_initial_sensors(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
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

    // ------------------------------------------------------------------- states

    fn publish_state(&mut self, bus: &mut Client) {
        let wire = self.state.wire();
        self.note(format!("bus:vehicle.state={wire}"));
        let _ = bus.state_push(StateKey::Vehicle, &[("state".into(), Val::Text(wire.into()))]);
    }

    fn guard_ctx(&mut self, dev: &mut dyn VehicleHardware) -> GuardCtx {
        // `IsKickstandUp` / `IsKickstandDown` fail in *opposite* directions on a
        // read error (`fsm_actions.go:1004-1020`): "down" fails closed, "up"
        // fails closed too, so a dead line can never grant drive.
        let (kickstand_up, kickstand_down) = match dev.read_input(IN_KICKSTAND) {
            Ok(down) => (!down, down),
            Err(_) => (false, true),
        };
        let seatbox_closed = dev.read_input(IN_SEATBOX_LOCK_SENSOR).unwrap_or_default();
        let brake_left = dev.read_input(IN_BRAKE_LEFT).unwrap_or(false);
        let brake_right = dev.read_input(IN_BRAKE_RIGHT).unwrap_or(false);
        GuardCtx {
            kickstand_up,
            kickstand_down,
            seatbox_closed,
            brakes_both: brake_left && brake_right,
            dashboard_ready: self.dashboard_ready && dev.ready(),
            handlebar_unlocked: self.handlebar_unlocked,
            can_abort_shutdown: !self.dbc_poweroff_sent,
            brake_hibernation_enabled: self.brake_hibernation_enabled,
            // Filled in by `dispatch` from the event payload; `false` unless a
            // `prepare-hibernate:<id>` is being dispatched.
            hibernate_prep_current: false,
        }
    }

    /// `IsHibernatePreparationCurrent` (`fsm_actions.go`): the `prepare-hibernate`
    /// payload id must still equal `power-manager.hibernate-request-id`, so a
    /// cancelled or superseded request cannot move the vehicle.
    fn hibernate_prep_current(&mut self, payload: Option<&str>, bus: &mut Client) -> bool {
        let Some(id) = payload else { return false };
        if id.is_empty() {
            return false;
        }
        bus.state_get(StateKey::PowerManager)
            .ok()
            .and_then(|h| field_text(&h, F_HIBERNATE_REQUEST_ID))
            .as_deref()
            == Some(id)
    }

    /// Dispatch one event. Returns whether a transition happened.
    fn dispatch(&mut self, ev: Event, bus: &mut Client, dev: &mut dyn VehicleHardware) -> bool {
        self.dispatch_payload(ev, None, bus, dev)
    }

    /// [`Service::dispatch`] with the `lock-hibernate` request id (the only
    /// event whose guard reads a payload).
    fn dispatch_payload(
        &mut self,
        ev: Event,
        payload: Option<&str>,
        bus: &mut Client,
        dev: &mut dyn VehicleHardware,
    ) -> bool {
        let mut ctx = self.guard_ctx(dev);
        if ev == Event::LockHibernate {
            ctx.hibernate_prep_current = self.hibernate_prep_current(payload, bus);
        }
        let Some(rule) = fsm::lookup(self.state, ev, &ctx) else {
            log::debug!(
                "event {} in {}: no transition",
                ev.wire(),
                self.state.wire()
            );
            self.note(format!("fsm:drop {} in {}", ev.wire(), self.state.wire()));
            return false;
        };
        let from = self.state;
        log::info!(
            "state {} -> {} on {}",
            from.wire(),
            rule.to.wire(),
            ev.wire()
        );
        self.note(format!(
            "fsm:{} -> {} on {}",
            from.wire(),
            rule.to.wire(),
            ev.wire()
        ));

        // Transition action, then parent exit, then target entry.
        match rule.action {
            Some(Action::OnUnlock) => self.on_unlock(bus, dev),
            Some(Action::OnForceLock) | Some(Action::OnSeatboxButton) => {
                if ev == Event::SeatboxButton {
                    self.open_seatbox(bus, dev);
                }
            }
            Some(Action::OnLockHibernate) => {
                self.note("action:lock-hibernate (pm preparation)");
                self.hibernation_request = true;
                self.physical_hibernation_request = false;
            }
            Some(Action::OnHibernationComplete) => {
                self.note("action:hibernation-complete (physical confirm)");
                self.hibernation_request = true;
                self.physical_hibernation_request = true;
            }
            None => {}
        }
        if from.in_at_rest_family() && !rule.to.in_at_rest_family() {
            self.exit_at_rest(bus);
        }
        self.exit_state(from, bus, dev);
        self.state = rule.to;
        if !from.in_at_rest_family() && rule.to.in_at_rest_family() {
            self.enter_at_rest(bus);
        }
        self.enter_state(from, Some(ev), bus, dev);
        self.publish_state(bus);
        self.after_state_change(from, bus, dev);
        true
    }

    fn enter_state(
        &mut self,
        from: VehicleState,
        ev: Option<Event>,
        bus: &mut Client,
        dev: &mut dyn VehicleHardware,
    ) {
        // Every hibernation timer is state-scoped: clear them all, then arm the
        // one(s) the target state owns.
        self.hibernation_initial_at = None;
        self.hibernation_confirm_at = None;
        self.hibernation_force_at = None;
        self.hibernation_final_at = None;

        match self.state {
            VehicleState::Standby => self.enter_standby(Some(from), bus, dev),
            VehicleState::Parked => self.enter_parked(from, bus, dev),
            VehicleState::ReadyToDrive => self.enter_ready_to_drive(from, bus, dev),
            VehicleState::WaitingSeatbox => {
                self.waiting_seatbox_at = Some(self.now + self.cfg.waiting_seatbox_timeout_ms);
            }
            VehicleState::ShuttingDown => {
                self.enter_shutting_down(matches!(ev, Some(Event::ForceLock | Event::DbcUpdateComplete)), bus, dev)
            }
            VehicleState::HopOn => self.enter_hop_on(bus, dev),
            // `hop-on-learning`: no entry action — the learning sibling shares
            // hop-on's state shape but plays no user-facing side-effect.
            VehicleState::HopOnLearning => {}
            VehicleState::HibernationInitialHold => {
                self.hibernation_initial_at = Some(self.now + T_HIBERNATION_INITIAL);
                self.note(format!(
                    "fsm:hibernation-initial-hold (both brakes held, {}s silent wait)",
                    T_HIBERNATION_INITIAL / 1_000
                ));
            }
            VehicleState::HibernationAwaitingConfirm => {
                self.hibernation_confirm_at = Some(self.now + T_HIBERNATION_CONFIRM);
                self.hibernation_force_at = Some(self.now + T_HIBERNATION_FORCE);
                self.note("fsm:hibernation-awaiting-confirm");
            }
            VehicleState::HibernationSeatbox => {
                self.note("fsm:hibernation-seatbox (please close the seatbox)");
            }
            VehicleState::HibernationConfirm => {
                self.hibernation_final_at = Some(self.now + T_HIBERNATION_FINAL);
                self.note("fsm:hibernation-confirm (final confirmation)");
            }
        }
    }

    /// `ExitHopOn` (`fsm_actions.go:917`): drop any positioning window, play
    /// the reverse cue, and release the lock only when hop-on engaged it.
    fn exit_state(&mut self, from: VehicleState, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        if from != VehicleState::HopOn {
            return;
        }
        self.cancel_handlebar_lock();
        let owned = self.hop_on_lock_owned;
        self.hop_on_lock_owned = false;
        self.note("fsm:exit hop-on");
        let (l, r) = self.brake_states(dev);
        self.cue(
            dev,
            if l || r {
                CUE_STANDBY_TO_PARKED_BRAKE_ON
            } else {
                CUE_STANDBY_TO_PARKED_BRAKE_OFF
            },
        );
        if owned {
            self.note("hop-on: releasing the steering lock it engaged");
            // The owned release is independent of the cancellable retry loop:
            // one pulse, then a sensor-confirmed latch update.
            self.cancel_handlebar_unlock();
            self.handlebar_unlock_attempts = 1;
            self.pulse_handlebar_lock(bus, dev, false);
            self.handlebar_unlock_at =
                Some(self.now + self.cfg.handlebar_lock_pulse_ms + T_HANDLEBAR_UNLOCK_DELAY);
        }
    }

    fn enter_at_rest(&mut self, bus: &mut Client) {
        self.keyless_countdown_active = false;
        if self.auto_standby_seconds == 0 {
            return;
        }
        self.arm_auto_standby(bus, u64::from(self.auto_standby_seconds) * 1_000);
    }

    fn exit_at_rest(&mut self, bus: &mut Client) {
        self.keyless_countdown_active = false;
        self.cancel_auto_standby(bus);
    }

    fn reset_auto_standby(&mut self, bus: &mut Client) {
        if self.keyless_countdown_active {
            self.note("interaction during lock-on-disconnect countdown; cancelling");
            self.clear_keyless_countdown(bus);
            return;
        }
        if self.state == VehicleState::Parked && self.auto_standby_seconds > 0 {
            self.arm_auto_standby(bus, u64::from(self.auto_standby_seconds) * 1_000);
        }
    }

    /// `startStandbyCountdown` (`system.go:866`): arm the auto-standby timer for
    /// `duration` and publish the deadline as Unix seconds.
    fn arm_auto_standby(&mut self, bus: &mut Client, duration_ms: u64) {
        if duration_ms == 0 || !self.onboarding_completed {
            return;
        }
        let deadline = self.now + duration_ms;
        self.auto_standby_at = Some(deadline);
        self.note(format!("timer:auto-standby={deadline}"));
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[(
                "auto-standby-deadline".into(),
                Val::Text((self.wall_ms().saturating_add(duration_ms) / 1_000).to_string()),
            )],
        );
    }

    /// `cancelAutoStandbyTimer` (`system.go:887`): drop the timer and the
    /// published deadline.
    fn cancel_auto_standby(&mut self, bus: &mut Client) {
        self.auto_standby_at = None;
        self.note("timer:auto-standby=cancelled");
        let _ = bus.state_push(StateKey::Vehicle, &[("auto-standby-deadline".into(), Val::Absent)]);
    }

    /// `clearKeylessCountdown` (`system.go:1006`): cancel the countdown and
    /// restore the idle timer when still parked with it enabled.
    fn clear_keyless_countdown(&mut self, bus: &mut Client) {
        self.keyless_countdown_active = false;
        self.cancel_auto_standby(bus);
        if self.state == VehicleState::Parked && self.auto_standby_seconds > 0 {
            self.arm_auto_standby(bus, u64::from(self.auto_standby_seconds) * 1_000);
        }
    }

    fn enter_standby(
        &mut self,
        from: Option<VehicleState>,
        bus: &mut Client,
        dev: &mut dyn VehicleHardware,
    ) {
        self.cancel_handlebar_unlock();
        // Turn off any active blinkers.
        self.blinker_off(dev, bus);
        self.resync_handlebar_latch(bus, dev);

        let from_parked = from == Some(VehicleState::Parked);
        if from_parked {
            if self.handlebar_unlocked_override {
                self.note("service-mode: skipping handlebar re-lock on standby");
            } else {
                self.lock_handlebar(bus, dev);
                let (l, r) = self.brake_states(dev);
                self.cue(
                    dev,
                    if l || r {
                        CUE_PARKED_TO_STANDBY_BRAKE_ON
                    } else {
                        CUE_PARKED_TO_STANDBY_BRAKE_OFF
                    },
                );
            }
        }
        self.set_power(bus, dev, OUT_DASHBOARD_POWER, false);
        self.cue(dev, CUE_ALL_OFF);
        self.dbc_poweroff_sent = false;
    }

    fn enter_parked(
        &mut self,
        from: VehicleState,
        bus: &mut Client,
        dev: &mut dyn VehicleHardware,
    ) {
        self.pending_engine_poweroff = false;
        // Brake before power, so the motor cannot turn while the controller
        // comes up. Without a confirmed brake the ECU is driven dark instead
        // (`fsm_actions.go:452-484`).
        if self.write_output_faulted(bus, dev, OUT_ENGINE_BRAKE, true) {
            self.note("engine brake engaged");
            self.set_power(bus, dev, OUT_ENGINE_POWER, true);
        } else {
            self.set_power(bus, dev, OUT_ENGINE_POWER, false);
            let _ = bus.fault_raise(
                FAULT_GROUP,
                &FAULT_ECU_HELD_UNPOWERED.to_string(),
                "engine controller held unpowered, the engine brake could not be engaged",
            );
        }
        self.unlock_handlebar_if_needed(bus, dev);

        self.set_power(bus, dev, OUT_DASHBOARD_POWER, true);

        if from == VehicleState::ReadyToDrive {
            self.cue(dev, CUE_DRIVE_TO_PARKED);
        }
        if from == VehicleState::Standby {
            let (l, r) = self.brake_states(dev);
            self.cue(
                dev,
                if l || r {
                    CUE_STANDBY_TO_PARKED_BRAKE_ON
                } else {
                    CUE_STANDBY_TO_PARKED_BRAKE_OFF
                },
            );
            self.restore_blinker(bus, dev);
        }
        if from == VehicleState::ShuttingDown {
            let (l, r) = self.brake_states(dev);
            self.cue(
                dev,
                if l || r {
                    CUE_STANDBY_TO_PARKED_BRAKE_ON
                } else {
                    CUE_STANDBY_TO_PARKED_BRAKE_OFF
                },
            );
        }
    }

    fn enter_ready_to_drive(
        &mut self,
        from: VehicleState,
        bus: &mut Client,
        dev: &mut dyn VehicleHardware,
    ) {
        if !dev.ready() || self.read_opt(dev, IN_HANDLEBAR_LOCK_SENSOR) != Some(true) {
            self.note("drive refused: mandatory hardware unavailable or steering not verified unlocked");
            let _ = bus.fault_raise(FAULT_GROUP, &FAULT_STEERING_UNLOCK_FAILED.to_string(), "drive refused: steering unlock or hardware not verified");
            self.force_state(VehicleState::Parked, bus, dev);
            return;
        }
        let _ = bus.fault_clear(FAULT_GROUP, &FAULT_STEERING_UNLOCK_FAILED.to_string());
        self.pending_engine_poweroff = false;
        // An earlier closing pulse must be cancelled before drive power changes.
        self.write_output(dev, OUT_HANDLEBAR_LOCK_CLOSE, false);
        self.rtd_entry_ms = Some(self.now);
        self.unlock_handlebar_if_needed(bus, dev);
        // Drive GPIO outputs before any bus publish: engine power, then
        // dashboard power, then the engine brake.
        self.set_power(bus, dev, OUT_ENGINE_POWER, true);
        let dashboard_ok = self.set_power(bus, dev, OUT_DASHBOARD_POWER, true);
        if !dashboard_ok {
            // A failed dashboard rail must not leave the controller powered
            // with the brake following the levers.
            self.set_power(bus, dev, OUT_ENGINE_POWER, false);
            self.note("fsm:recover dashboard-not-ready");
            self.dispatch(Event::DashboardNotReady, bus, dev);
            return;
        }
        let (l, r) = self.brake_states(dev);
        self.write_output_faulted(bus, dev, OUT_ENGINE_BRAKE, l || r);

        self.cue(dev, CUE_PARKED_TO_DRIVE);

        if from == VehicleState::Standby {
            self.publish_brakes(bus, l, r);
            if l || r {
                self.cue(dev, CUE_BRAKE_OFF_TO_ON);
            }
        }
    }

    fn enter_shutting_down(
        &mut self,
        forced: bool,
        bus: &mut Client,
        dev: &mut dyn VehicleHardware,
    ) {
        // Reaching `shutting-down` is a deliberate, orderly shutdown: drop any
        // restore marker from this power session so it never outlives the
        // session that wrote it.
        self.clear_restore_attempt(bus);
        self.dbc_poweroff_sent = false;
        self.pending_unlock = false;
        self.cancel_handlebar_unlock();
        // A normal lock keeps fresh ECU motion evidence available until the
        // bounded close/positioning sequence completes. Force-lock still cuts
        // propulsion immediately and never closes the steering.
        self.pending_engine_poweroff = !forced && !self.handlebar_unlocked_override;
        if !self.write_output_faulted(bus, dev, OUT_ENGINE_BRAKE, true) {
            self.pending_engine_poweroff = false;
        }
        if self.pending_engine_poweroff && self.read_opt(dev, IN_HANDLEBAR_LOCK_SENSOR) == Some(true)
            && !self.set_power(bus, dev, OUT_ENGINE_POWER, true) { self.pending_engine_poweroff = false; }
        if !self.pending_engine_poweroff { self.set_power(bus, dev, OUT_ENGINE_POWER, false); }

        let (l, r) = self.brake_states(dev);
        self.cue(
            dev,
            if l || r {
                CUE_PARKED_TO_STANDBY_BRAKE_ON
            } else {
                CUE_PARKED_TO_STANDBY_BRAKE_OFF
            },
        );

        if forced {
            self.write_output(dev, OUT_HANDLEBAR_LOCK_CLOSE, false);
            self.cancel_handlebar_lock();
            self.note("handlebar:lock=skipped (force-lock)");
        } else if self.handlebar_unlocked_override {
            self.note("service-mode: skipping handlebar lock during shutdown");
        } else if self.pending_engine_poweroff {
            self.lock_handlebar(bus, dev);
        }

        self.shutdown_at = Some(self.now + self.cfg.shutdown_timeout_ms);

        // A hibernation request overrides a DBC-download hold, but never an
        // install-time block: an installer holding `install:dbc` keeps the DBC
        // powered until it releases the block.
        let mut updating = self.dbc_updating;
        if self.dbc_updating && self.hibernation_request {
            // Drop the hold only when `power:inhibits` is readable and free of
            // `install:dbc`; treat an unreadable set as blocked so we never cut
            // power mid-install.
            let install_blocked = match bus.set_all(SET_POWER_INHIBITS) {
                Ok(m) => holds_dbc_install(&m),
                Err(_) => true,
            };
            if !install_blocked {
                self.note("hibernate: dropping the DBC update hold (no install block)");
                self.dbc_updating = false;
                updating = false;
                let _ = bus.set_remove(SET_POWER_INHIBITS, INHIBIT_DBC_UPDATE);
            }
        }

        // Ask the DBC to halt cleanly; the GPIO cut in enter_standby is the
        // hard backstop. Suppressed while a DBC update is still in flight, but
        // not for the post-update shutdown (`complete-dbc` clears the flag
        // before entering `shutting-down`).
        if updating {
            self.note("queue:dbc:command=poweroff suppressed (DBC update in progress)");
        } else {
            self.note("queue:dbc:command=poweroff");
            if bus.queue_send(Q_DBC_COMMAND, b"poweroff").is_ok() {
                self.dbc_poweroff_sent = true;
            }
        }
    }

    fn enter_hop_on(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        let (l, r) = self.brake_states(dev);
        self.cue(
            dev,
            if l || r {
                CUE_PARKED_TO_STANDBY_BRAKE_ON
            } else {
                CUE_PARKED_TO_STANDBY_BRAKE_OFF
            },
        );
        // `EnterHopOn` arms the same positioning window as a park→standby lock;
        // ownership is recorded only once the sensor confirms the engagement.
        self.lock_handlebar(bus, dev);
    }

    // -------------------------------------------------------------- OTA

    /// Handle `start-dbc`: latch `vehicle.dbc-updating`, raise the suspend-only
    /// inhibitor so the MDB stays awake, hold the dashboard rail powered, and
    /// arm the watchdog. State-agnostic — the FSM state is not touched.
    fn dbc_update_start(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        self.dbc_updating = true;
        // A fresh update starts with the long timeout until its own heartbeat
        // arrives.
        self.dbc_heartbeat_seen = false;
        self.publish_dbc_updating(bus, true);
        self.note(format!("bus:set:{SET_POWER_INHIBITS}={INHIBIT_DBC_UPDATE}"));
        let _ = bus.set_add(SET_POWER_INHIBITS, INHIBIT_DBC_UPDATE);
        // Ensure the dashboard is powered on for the duration.
        self.set_power(bus, dev, OUT_DASHBOARD_POWER, true);
        self.arm_dbc_watchdog();
    }

    /// Handle `complete-dbc`: drop the flag, the inhibitors, and the watchdog.
    /// In `stand-by`, dispatches `DbcUpdateComplete` so the FSM transitions to
    /// `shutting-down` for a clean DBC poweroff; anywhere else the dashboard
    /// stays on.
    fn dbc_update_complete(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        self.stop_dbc_watchdog();
        self.dbc_updating = false;
        self.publish_dbc_updating(bus, false);
        self.note(format!(
            "bus:set:{SET_POWER_INHIBITS} remove {INHIBIT_DBC_UPDATE}"
        ));
        let _ = bus.set_remove(SET_POWER_INHIBITS, INHIBIT_DBC_UPDATE);
        // The install-time reboot block belongs to the installer, but it is ours
        // to clear once the install is over — and over is not the same as
        // successful (`redis_handlers.go:231`).
        self.note(format!(
            "bus:set:{SET_POWER_INHIBITS} remove {INHIBIT_DBC_INSTALL}"
        ));
        remove_inhibitors_by_who(bus, INHIBIT_DBC_INSTALL);

        if self.state == VehicleState::Standby {
            self.note("fsm:dbc-update-complete in stand-by");
            self.dispatch(Event::DbcUpdateComplete, bus, dev);
        }
    }

    /// `handleDbcWatchdogTimeout` (`core/redis_handlers.go:809-866`): a wedged
    /// update — no `:dbc` OTA activity for the watchdog window. Clear the flag
    /// and both inhibitors, then, if the vehicle is in `stand-by`, *schedule*
    /// the dashboard cut five seconds out (`redis_handlers.go:856`) instead of
    /// cutting now: the wedged DBC gets the same grace a clean shutdown gives it.
    fn on_dbc_watchdog_expired(&mut self, bus: &mut Client) {
        if !self.dbc_updating {
            return;
        }
        self.dbc_updating = false;
        self.publish_dbc_updating(bus, false);
        self.note(format!(
            "bus:set:{SET_POWER_INHIBITS} remove {INHIBIT_DBC_UPDATE}"
        ));
        let _ = bus.set_remove(SET_POWER_INHIBITS, INHIBIT_DBC_UPDATE);
        self.note(format!(
            "bus:set:{SET_POWER_INHIBITS} remove {INHIBIT_DBC_INSTALL}"
        ));
        remove_inhibitors_by_who(bus, INHIBIT_DBC_INSTALL);

        if self.should_power_off_after_watchdog(self.state) {
            let at = self.now + T_DASHBOARD_CUT_DELAY;
            self.dashboard_cut_at = Some(at);
            self.note(format!("timer:dashboard-cut={at}"));
        }
    }

    /// Cut dashboard power after a watchdog timeout only when in `stand-by`.
    /// (Map tiles are local/offline, and rail holds are enforced directly in
    /// [`Service::set_power`], so no extra deferred-power flags apply.)
    fn should_power_off_after_watchdog(&self, state: VehicleState) -> bool {
        state == VehicleState::Standby
    }

    /// `startDbcWatchdog` / `resetDbcWatchdog`: (re)arm the watchdog with the
    /// timeout that the current heartbeat knowledge selects.
    fn arm_dbc_watchdog(&mut self) {
        let deadline = self.now + self.dbc_watchdog_duration();
        self.dbc_watchdog_at = Some(deadline);
        self.note(format!("timer:dbc-watchdog={deadline}"));
    }

    fn stop_dbc_watchdog(&mut self) {
        if self.dbc_watchdog_at.is_some() {
            self.dbc_watchdog_at = None;
            self.note("timer:dbc-watchdog=cancelled");
        }
    }

    /// `dbcWatchdogDuration` (`core/system.go:2062-2068`): three minutes once a
    /// DBC heartbeat has been seen, fifteen otherwise.
    fn dbc_watchdog_duration(&self) -> u64 {
        if self.dbc_heartbeat_seen {
            T_DBC_HEARTBEAT
        } else {
            T_DBC_WATCHDOG
        }
    }

    /// `resetDbcWatchdog(field)` (`core/system.go:2070-2083`), called from the
    /// `ota` hash watcher: note a heartbeat, then re-arm the timer.
    fn reset_dbc_watchdog(&mut self, field: &str) {
        if field == OTA_HEARTBEAT_DBC {
            self.dbc_heartbeat_seen = true;
        }
        if self.dbc_watchdog_at.is_some() {
            self.arm_dbc_watchdog();
        }
    }

    /// Boot restore (`core/system.go:376-440`): if a DBC update was in flight —
    /// the `vehicle.dbc-updating` flag or an in-flight `ota.status:dbc` — restore
    /// the flag, seed the heartbeat knowledge, restart the watchdog and re-set
    /// the suspend-only inhibitor so `pm-service` keeps the MDB awake. Otherwise
    /// remove a stale inhibitor.
    fn restore_dbc_update(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        let flag = bus
            .state_get(StateKey::Vehicle)
            .ok()
            .and_then(|h| field_text(&h, F_DBC_UPDATING))
            .map(|v| v == "true")
            .unwrap_or(false);
        // `ota` — the update-service's hash (`ota.status:dbc`,
        // `ota.heartbeat:dbc`, …), the watched key the DBC's OTA lifecycle
        // rides on; the update service owns this handle.
        let ota = bus.state_get(StateKey::Ota).ok();
        let status = ota.as_ref().and_then(|h| field_text(h, OTA_STATUS_DBC));
        let in_flight = status
            .as_deref()
            .map(|s| OTA_STATUS_IN_FLIGHT.contains(&s))
            .unwrap_or(false);
        if !flag && !in_flight {
            // Not restoring: clean up a stale lifecycle inhibitor, and the
            // install-time reboot block with it (`system.go:442`) — a crash
            // mid-install must not leave the MDB unable to reboot.
            self.note(format!(
                "bus:set:{SET_POWER_INHIBITS} remove stale {INHIBIT_DBC_UPDATE}"
            ));
            let _ = bus.set_remove(SET_POWER_INHIBITS, INHIBIT_DBC_UPDATE);
            self.note(format!(
                "bus:set:{SET_POWER_INHIBITS} remove stale {INHIBIT_DBC_INSTALL}"
            ));
            remove_inhibitors_by_who(bus, INHIBIT_DBC_INSTALL);
            return;
        }
        // Seed the heartbeat-seen flag from the stored heartbeat: the watcher
        // never replays past field values, so without this a restart mid-update
        // would silently fall back to the long timeout.
        self.dbc_heartbeat_seen = ota
            .as_ref()
            .and_then(|h| field_text(h, OTA_HEARTBEAT_DBC))
            .map(|hb| !hb.is_empty())
            .unwrap_or(false);
        self.dbc_updating = true;
        self.note(format!("restore:dbc-updating status={status:?}"));
        self.publish_dbc_updating(bus, true);
        self.note(format!("bus:set:{SET_POWER_INHIBITS}={INHIBIT_DBC_UPDATE}"));
        let _ = bus.set_add(SET_POWER_INHIBITS, INHIBIT_DBC_UPDATE);
        // Keep the dashboard powered for the restored update.
        self.set_power(bus, dev, OUT_DASHBOARD_POWER, true);
        self.arm_dbc_watchdog();
    }

    fn publish_dbc_updating(&mut self, bus: &mut Client, updating: bool) {
        let wire = if updating { "true" } else { "false" };
        self.note(format!("bus:vehicle.{F_DBC_UPDATING}={wire}"));
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[(F_DBC_UPDATING.to_string(), Val::Text(wire.to_string()))],
        );
    }

    // ------------------------------------------------------------------ actions

    fn on_unlock(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        self.cancel_hibernation_request(bus);
        if !self.open_seatbox_on_unlock {
            return;
        }
        self.note("action:open-seatbox-on-unlock");
        self.open_seatbox(bus, dev);
    }

    /// `cancelHibernationRequest` (`fsm_actions.go`): clear both request flags
    /// and, if a request was armed, tell pm-service the intent is gone. Called
    /// from every `OnUnlock` and from an `unlock` that arrives while the DBC is
    /// already halting.
    fn cancel_hibernation_request(&mut self, bus: &mut Client) {
        let hibernating = self.hibernation_request;
        self.hibernation_request = false;
        self.physical_hibernation_request = false;
        if hibernating {
            self.note("queue:scooter:power=hibernate-cancel");
            let _ = bus.queue_send(Q_POWER, b"hibernate-cancel");
        }
    }

    /// `completeHibernationShutdown` (`fsm_actions.go`): fired once on the
    /// `shutting-down -> stand-by` edge. A **physical** brake-hold confirm
    /// submits its single `hibernate-manual` request here (after stand-by is
    /// published); a PM-originated preparation submits nothing, so it cannot
    /// overwrite pm-service's own timed intent.
    fn complete_hibernation_shutdown(&mut self, bus: &mut Client) {
        let physical = self.physical_hibernation_request;
        self.physical_hibernation_request = false;
        self.hibernation_request = false;
        if physical {
            self.note("queue:scooter:power=hibernate-manual");
            let _ = bus.queue_send(Q_POWER, b"hibernate-manual");
        }
    }

    // ACK the hold, then read the PM announcement. PM publishes that announcement
    // before its final inhibitor check, closing the check/suspend race in either order.
    //
    // Bookkeeping must never veto a physical control: a failed inhibit write
    // or an unreadable pm state only costs the hold — logged, pulse continues.
    // The one refusal is a pm already committed to sleeping, where the coil
    // would stay energised across the suspend; the caller publishes that reason
    // so a refused press is never silent.
    fn permit_pulse(&mut self, bus: &mut Client) -> Result<(), &'static str> {
        self.pulse_permitted = false;
        self.pulse_inhibit_owned = true; // even a failed call may have been applied/cached
        if bus.set_add(SET_POWER_INHIBITS, "vehicle-actuator").is_err() {
            self.note("power:inhibits: vehicle-actuator not acquired (bus error); pulsing without the hold");
        }
        let state = match bus.state_get(StateKey::PowerManager) {
            Ok(pm) => field_text(&pm, "state").unwrap_or_default(),
            Err(_) => {
                // Unknown is not sleeping: a failed read must not disable a
                // user-facing button.
                self.note("power-manager state unreadable; pulsing without the sleep check");
                String::new()
            }
        };
        let reason = match state.as_str() {
            "suspending" => Some("suspending"),
            "hibernating" | "hibernating-manual" | "hibernating-timer" | "hibernating-for" => {
                Some("hibernating")
            }
            "reboot" => Some("reboot"),
            _ => None,
        };
        if let Some(reason) = reason { return Err(reason); }
        self.pulse_permitted = true;
        Ok(())
    }

    fn reconcile_pulse_hold(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        for (i, line) in [OUT_SEATBOX_LOCK, OUT_HANDLEBAR_LOCK_CLOSE, OUT_HANDLEBAR_LOCK_OPEN].iter().enumerate() {
            let pulse_pending = if i == 0 { self.seatbox_pulse_off_at.is_some() } else { self.handlebar_coast_at.is_some() };
            if self.coil_maybe_high[i] && !pulse_pending { self.write_output(dev, line, false); }
        }
        if self.pulse_inhibit_owned && !self.coil_maybe_high.iter().any(|high| *high) {
            self.pulse_permitted = false;
            if bus.set_remove(SET_POWER_INHIBITS, "vehicle-actuator").is_ok() { self.pulse_inhibit_owned = false; }
        }
    }

    fn open_seatbox(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        if let Err(reason) = self.permit_pulse(bus) {
            // The rider pressed a physical button: say why nothing happens, in
            // the log and on the bus, instead of a silent no-op.
            self.note(format!("seatbox pulse refused: power-manager={reason}"));
            let _ = bus.state_push(
                StateKey::Vehicle,
                &[(
                    "seatbox:refused".into(),
                    Val::Text(format!("reason={reason}")),
                )],
            );
            return;
        }
        // A permitted press clears the last refusal reason.
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[("seatbox:refused".into(), Val::Text(String::new()))],
        );
        self.note("bus:topic:vehicle=seatbox:opened");
        let _ = bus.topic_publish(TOPIC_VEHICLE, b"seatbox:opened", TOPIC_MAX_LEN);
        self.write_output(dev, OUT_SEATBOX_LOCK, true);
        self.seatbox_pulse_off_at = Some(self.now + self.cfg.seatbox_pulse_ms);
    }

    /// `unlockHandlebarIfNeeded` (`state_transitions.go:45`): cancel any lock
    /// attempt, re-read the raw sensor, and — only if it still reads locked —
    /// start the unlock retry loop.
    fn unlock_handlebar_if_needed(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        self.cancel_handlebar_lock();
        self.handlebar_unlocked = self.read(dev, IN_HANDLEBAR_LOCK_SENSOR);
        if !self.handlebar_unlocked {
            self.unlock_handlebar(bus, dev);
        }
    }

    /// `pulseHandlebarLock`: active side high, complementary side low, dwell,
    /// then both low (coast).
    fn pulse_handlebar_lock(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware, lock: bool) -> bool {
        self.refresh_clock();
        if lock && !self.steering_close_allowed(dev) {
            self.note("handlebar:lock refused (no fresh stopped proof or unsafe state)");
            return false;
        }
        if let Err(reason) = self.permit_pulse(bus) {
            self.note(format!("steering pulse refused: power-manager={reason}"));
            return false;
        }
        // Complementary coil goes low before energizing the requested side.
        if !self.write_output(dev, if lock { OUT_HANDLEBAR_LOCK_OPEN } else { OUT_HANDLEBAR_LOCK_CLOSE }, false) { self.pulse_permitted = false; return false; }
        let ok = self.write_output(dev, if lock { OUT_HANDLEBAR_LOCK_CLOSE } else { OUT_HANDLEBAR_LOCK_OPEN }, true);
        self.handlebar_coast_at = Some(self.now + self.cfg.handlebar_lock_pulse_ms);
        ok
    }

    fn steering_close_allowed(&mut self, dev: &mut dyn VehicleHardware) -> bool {
        let motion_now = if self.realtime { boottime_ms() } else { self.now };
        !matches!(self.state, VehicleState::ReadyToDrive | VehicleState::HibernationInitialHold |
            VehicleState::HibernationAwaitingConfirm | VehicleState::HibernationSeatbox | VehicleState::HibernationConfirm)
            && self.motion_sample.is_some_and(|(sample, stopped)| stopped && sample <= motion_now && motion_now - sample <= 500)
            && dev.read_input(IN_KICKSTAND) == Ok(true)
            && dev.read_input(IN_HANDLEBAR_POSITION) == Ok(true)
    }

    fn cancel_unsafe_close(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        self.write_output(dev, OUT_HANDLEBAR_LOCK_CLOSE, false);
        if self.handlebar_lock_window_at.is_some() && self.state != VehicleState::ReadyToDrive {
            self.handlebar_lock_verify_at = Some(self.now + 100);
        } else { self.cancel_handlebar_lock(); }
        let _ = bus.fault_raise(FAULT_GROUP, &FAULT_STEERING_LOCK_NOT_CONFIRMED.to_string(), "steering close cancelled: stopped proof lost");
        self.note("handlebar:close cancelled (stopped proof lost)");
    }

    fn finish_engine_poweroff(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        if self.pending_engine_poweroff && self.handlebar_lock_window_at.is_none()
            && self.handlebar_lock_verify_at.is_none() && self.handlebar_coast_at.is_none() {
            self.pending_engine_poweroff = false;
            self.set_power(bus, dev, OUT_ENGINE_POWER, false);
        }
    }

    fn observe_motion(&mut self, bus: &mut Client) {
        use scootie_bus::state_keys_capnp::StateKey;
        let Ok(h) = bus.state_get(StateKey::EngineEcu) else { self.motion_sample = None; return; };
        let source = field_text(&h, "motion:source").filter(|s| !s.is_empty());
        let sequence = field_text(&h, "motion:sequence").and_then(|v| v.parse::<u64>().ok());
        let sample = field_text(&h, "motion:sample-boottime-ms").and_then(|v| v.parse::<u64>().ok());
        let stopped = field_text(&h, "motion:stopped").as_deref() == Some("true");
        if source.is_none() || sample.is_none() || sequence.is_none() { self.motion_sample = None; return; }
        let sequence = sequence.unwrap();
        if source != self.motion_source {
            self.motion_source = source;
            self.motion_sequence = sequence;
            self.motion_sample = None; // first observation after restart is not continuity proof
            return;
        }
        if sequence < self.motion_sequence { self.motion_sample = None; return; }
        if sequence == self.motion_sequence && self.motion_sample.is_none() { return; }
        self.motion_sequence = sequence;
        self.motion_sample = Some((sample.unwrap(), stopped));
    }

    /// `cancelHandlebarLock` (`state_transitions.go:13`): the positioning
    /// window and any pending verification are dropped.
    fn cancel_handlebar_lock(&mut self) {
        self.handlebar_lock_window_at = None;
        self.handlebar_lock_verify_at = None;
        self.handlebar_lock_attempts = 0;
    }

    /// `handleBleStatusChange` (`system.go:948`): a **connected→disconnected**
    /// edge while parked arms a short standby countdown; a reconnect during that
    /// window cancels it.
    fn handle_ble_status(&mut self, status: &str, bus: &mut Client) {
        let prev = self.last_ble_status.replace(status.to_string());
        match status {
            "disconnected" => {
                if prev.as_deref() != Some("connected")
                    || self.lock_on_ble_disconnect_seconds == 0
                    || self.keyless_countdown_active
                    || self.state != VehicleState::Parked
                {
                    return;
                }
                self.note(format!(
                    "ble disconnected while parked; locking in {} s",
                    self.lock_on_ble_disconnect_seconds
                ));
                self.keyless_countdown_active = true;
                self.cancel_auto_standby(bus);
                self.arm_auto_standby(bus, u64::from(self.lock_on_ble_disconnect_seconds) * 1_000);
            }
            "connected" if self.keyless_countdown_active => {
                self.note("ble reconnected during lock countdown; cancelling");
                self.clear_keyless_countdown(bus);
            }
            _ => {}
        }
    }

    /// `resyncBrakeLight` (`system.go:1018`): replay the on-cue if a lever is
    /// still held after the dashboard menu closes.
    fn resync_brake_light(&mut self, dev: &mut dyn VehicleHardware) {
        if !matches!(
            self.state,
            VehicleState::Parked | VehicleState::ReadyToDrive
        ) {
            return;
        }
        let (l, r) = self.brake_states(dev);
        if l || r {
            self.cue(dev, CUE_BRAKE_OFF_TO_ON);
        }
    }

    /// `cancelHandlebarUnlock` (`state_transitions.go:30`).
    fn cancel_handlebar_unlock(&mut self) {
        self.handlebar_unlock_at = None;
        self.handlebar_unlock_attempts = 0;
    }

    /// `lockHandlebar` (`state_transitions.go:75`): lock immediately when the
    /// bars are in the detent, otherwise arm the 60 s positioning window and
    /// lock when `handlebar_position` reports arrival.
    fn lock_handlebar(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        self.cancel_handlebar_lock();
        if self.read_opt(dev, IN_HANDLEBAR_LOCK_SENSOR) == Some(false) { return; }
        self.handlebar_lock_window_at = Some(self.now + T_HANDLEBAR_LOCK_WINDOW);
        match self.read_opt(dev, IN_HANDLEBAR_POSITION) {
            Some(true) => self.lock_handlebar_attempt(bus, dev),
            Some(false) => {
                self.note("handlebar:lock window armed (bars out of position)");
                self.handlebar_lock_window_at = Some(self.now + T_HANDLEBAR_LOCK_WINDOW);
            }
            None => self.note("handlebar:lock skipped (position read failed)"),
        }
    }

    /// `lockHandlebarWithRetry`, one attempt: pulse, then verify the sensor
    /// after `handlebarLockRetryDelay`.
    fn lock_handlebar_attempt(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        self.refresh_clock();
        if !self.steering_close_allowed(dev) {
            // Await fresh proof without spending an actuator attempt. The
            // initial positioning deadline still bounds this wait.
            self.handlebar_lock_verify_at = Some(self.now + 100);
            return;
        }
        self.handlebar_lock_attempts += 1;
        self.note(format!(
            "handlebar:lock attempt {}/{}",
            self.handlebar_lock_attempts, HANDLEBAR_LOCK_RETRIES
        ));
        self.pulse_handlebar_lock(bus, dev, true);
        self.handlebar_lock_verify_at =
            Some(self.now + self.cfg.handlebar_lock_pulse_ms + T_HANDLEBAR_RETRY_DELAY);
    }

    /// The verification half of `lockHandlebarWithRetry`, run at the deadline.
    fn verify_handlebar_lock(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        let Some(unlocked) = self.read_opt(dev, IN_HANDLEBAR_LOCK_SENSOR) else {
            self.note("handlebar:lock verify skipped (sensor read failed)");
            let _ = bus.fault_raise(FAULT_GROUP, &FAULT_STEERING_LOCK_NOT_CONFIRMED.to_string(), "steering lock sensor unavailable");
            self.cancel_handlebar_lock();
            return;
        };
        self.handlebar_unlocked = unlocked;
        if !unlocked {
            self.note("handlebar:locked (sensor confirmed)");
            let _ = bus.fault_clear(FAULT_GROUP, &FAULT_STEERING_LOCK_NOT_CONFIRMED.to_string());
            self.set_handlebar_latch(bus, true);
            if self.state == VehicleState::HopOn || self.state == VehicleState::HopOnLearning {
                self.hop_on_lock_owned = true;
            }
            self.cancel_handlebar_lock();
        } else if self.handlebar_lock_attempts < HANDLEBAR_LOCK_RETRIES {
            self.lock_handlebar_attempt(bus, dev);
        } else {
            let _ = bus.fault_raise(FAULT_GROUP, &FAULT_STEERING_LOCK_NOT_CONFIRMED.to_string(), "steering lock not confirmed");
            self.note("handlebar:lock failed (sensor still unlocked)");
            self.cancel_handlebar_lock();
        }
    }

    /// `unlockHandlebar` (`state_transitions.go:246`): pulse, verify after the
    /// settle delay, retry the first three attempts back-to-back and then with
    /// a growing (capped at 5 s) backoff, for as long as the vehicle stays in
    /// parked or ready-to-drive.
    fn unlock_handlebar(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        self.cancel_handlebar_unlock();
        self.note("handlebar:unlock");
        self.handlebar_unlock_attempts = 1;
        self.pulse_handlebar_lock(bus, dev, false);
        self.handlebar_unlock_at =
            Some(self.now + self.cfg.handlebar_lock_pulse_ms + T_HANDLEBAR_UNLOCK_DELAY);
    }

    fn verify_handlebar_unlock(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        let Some(unlocked) = self.read_opt(dev, IN_HANDLEBAR_LOCK_SENSOR) else {
            self.note("handlebar:unlock verify skipped (sensor read failed)");
            self.cancel_handlebar_unlock();
            return;
        };
        self.handlebar_unlocked = unlocked;
        if unlocked {
            self.note("handlebar:unlocked (sensor confirmed)");
            self.set_handlebar_latch(bus, false);
            self.cancel_handlebar_unlock();
            return;
        }
        if !matches!(
            self.state,
            VehicleState::Parked | VehicleState::ReadyToDrive
        ) {
            self.note("handlebar:unlock stopped (state changed)");
            self.cancel_handlebar_unlock();
            return;
        }
        let delay = if self.handlebar_unlock_attempts <= HANDLEBAR_UNLOCK_RETRIES {
            T_HANDLEBAR_UNLOCK_DELAY
        } else {
            (u64::from(self.handlebar_unlock_attempts - HANDLEBAR_UNLOCK_RETRIES) * 1_000)
                .min(5_000)
        };
        self.handlebar_unlock_attempts += 1;
        self.note(format!(
            "handlebar:unlock retry {} in {delay} ms",
            self.handlebar_unlock_attempts
        ));
        self.pulse_handlebar_lock(bus, dev, false);
        self.handlebar_unlock_at = Some(self.now + self.cfg.handlebar_lock_pulse_ms + delay);
    }

    /// Publish the latched (commanded/confirmed) lock state
    /// (`SetHandlebarLockLatched`).
    fn set_handlebar_latch(&mut self, bus: &mut Client, locked: bool) {
        self.handlebar_latched_locked = locked;
        self.note(format!(
            "bus:vehicle.handlebar.lock-state={}",
            if locked { "locked" } else { "unlocked" }
        ));
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[(
                "handlebar:lock-state".into(),
                Val::Text(if locked { "locked" } else { "unlocked" }.into()),
            )],
        );
    }

    /// `isHornAllowed` (`system.go:1043`): the `scooter.enable-horn` mode.
    fn horn_allowed(&self) -> bool {
        match self.horn_enable_mode.as_str() {
            "false" => false,
            "in-drive" => self.state == VehicleState::ReadyToDrive,
            _ => true,
        }
    }

    /// `seatboxBlocksHorn` (`system.go:1061`): an open lid can rest on the
    /// button, so the manual horn is muted while the scooter is unlocked.
    fn seatbox_blocks_horn(&mut self, dev: &mut dyn VehicleHardware) -> bool {
        if self.horn_when_seatbox_open || self.read(dev, IN_SEATBOX_LOCK_SENSOR) {
            return false;
        }
        self.state != VehicleState::Standby
    }

    /// `scooter.handlebar-unlocked` (service mode): release the latch and
    /// suppress auto re-lock; clearing it re-locks only in stand-by.
    fn apply_handlebar_override(
        &mut self,
        bus: &mut Client,
        dev: &mut dyn VehicleHardware,
        unlock: bool,
    ) {
        self.handlebar_unlocked_override = unlock;
        if unlock {
            self.note("service-mode: handlebar stays unlocked");
            self.cancel_handlebar_lock();
            self.pulse_handlebar_lock(bus, dev, false);
            self.set_handlebar_latch(bus, false);
        } else if self.state == VehicleState::Standby {
            self.note("service-mode off: re-locking in stand-by");
            self.lock_handlebar(bus, dev);
        }
    }

    fn set_power(
        &mut self,
        bus: &mut Client,
        dev: &mut dyn VehicleHardware,
        component: &str,
        enabled: bool,
    ) -> bool {
        self.set_power_ex(bus, dev, component, enabled, false)
    }

    /// Drive a power rail, with an optional `force` override
    /// (`dashboard:off:force`) that bypasses the in-progress-update guard.
    fn set_power_ex(
        &mut self,
        bus: &mut Client,
        dev: &mut dyn VehicleHardware,
        component: &str,
        enabled: bool,
        force: bool,
    ) -> bool {
        // An update in progress holds the dashboard rail for both shutdown and
        // manual `dashboard:off`; only `:force` overrides it.
        if component == OUT_DASHBOARD_POWER && !enabled && !force && self.dbc_updating {
            self.note("bus:dashboard-power=held (update in progress)");
            return true;
        }

        if component == OUT_DASHBOARD_POWER && !enabled && self.dashboard_ready {
            // The dashboard cannot clear its own flag before losing power.
            self.dashboard_ready = false;
            self.note("bus:dashboard.ready=false");
            let _ = bus.state_push(StateKey::Dashboard, &[("ready".into(), Val::Bool(false))]);
        }

        // GPIO first: BOT-03's ordering claim is that the rail is driven before
        // any bus state reflects it.
        let ok = self.write_output_faulted(bus, dev, component, enabled);

        // Cutting the dashboard rail is the only reliable place to release the
        // DBC's transfer inhibitor: its owner dies with this cut and its deferred
        // removal never runs (`system.go:1818-1832`).
        if component == OUT_DASHBOARD_POWER && !enabled {
            self.note(format!(
                "bus:set:{SET_POWER_INHIBITS} remove download-transfer:dbc"
            ));
            remove_inhibitors_by_who(bus, "download-transfer:dbc");
        }

        if component == OUT_DASHBOARD_POWER {
            let wire = on_off(enabled);
            self.note(format!("bus:vehicle.dashboard:power={wire}"));
            let _ = bus.state_push(
                StateKey::Vehicle,
                &[("dashboard:power".into(), Val::Text(wire.into()))],
            );
            // LNK-02 seam: the `system` key carries the dashboard power `leaf`
            // slaves the ppp link to.
            self.note(format!("bus:system.dashboard-power={wire}"));
            let _ = bus.state_push(
                StateKey::System,
                &[("dashboard-power".into(), Val::Text(wire.into()))],
            );

            // An open gate keeps usb0 up regardless of dashboard power.
            if self.usb0_gate_state() == Usb0Gate::Open {
                self.note("usb0:link=up (gate open)");
                let _ = dev.set_usb0(true);
            } else {
                self.note(format!("usb0:link={}", if enabled { "up" } else { "down" }));
                let _ = dev.set_usb0(enabled);
            }
            self.record_usb0_gate(bus, self.usb0_gate_state());
        }

        if component == OUT_ENGINE_POWER {
            let wire = on_off(enabled);
            self.note(format!("bus:vehicle.engine-power={wire}"));
            let _ = bus.state_push(
                StateKey::Vehicle,
                &[("engine-power".into(), Val::Text(wire.into()))],
            );
            // The controller is powered again, so the brake-ordering interlock
            // no longer holds it dark (`finishPowerOutput`): the only condition
            // that resolves fault 7.
            if enabled {
                let _ = bus.fault_clear(FAULT_GROUP, &FAULT_ECU_HELD_UNPOWERED.to_string());
            }
        }
        ok
    }

    /// `handleHardwareRequest` (`redis_handlers.go:315-345`): a
    /// `component:action`, optionally `:force`. `force` only changes
    /// `dashboard:off`: it overrides the in-progress-update refusal and skips
    /// the clean `dbc:command poweroff` plus its grace window.
    fn hardware_request(&mut self, payload: &str, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        let mut parts = payload.split(':');
        let (Some(component), Some(action), third) = (parts.next(), parts.next(), parts.next())
        else {
            self.note(format!("hardware:invalid command format {payload:?}"));
            return;
        };
        if parts.next().is_some() {
            self.note(format!("hardware:invalid command format {payload:?}"));
            return;
        }
        let force = third == Some("force");
        match (component, action) {
            ("dashboard", "on") => {
                self.set_power(bus, dev, OUT_DASHBOARD_POWER, true);
            }
            ("dashboard", "off") => {
                if !force && self.dbc_updating {
                    self.note(
                        "hardware:dashboard:off refused (DBC update in progress; use :force)",
                    );
                    return;
                }
                if !force {
                    // Ask the DBC to halt cleanly and give it the grace window
                    // before cutting the rail; `:force` skips both.
                    self.note("queue:dbc:command=poweroff");
                    let _ = bus.queue_send(Q_DBC_COMMAND, b"poweroff");
                    let at = self.now + T_DBC_POWEROFF_GRACE;
                    self.dashboard_cut_at = Some(at);
                    self.note(format!("timer:dashboard-cut={at}"));
                    return;
                }
                self.set_power_ex(bus, dev, OUT_DASHBOARD_POWER, false, force);
            }
            ("engine", "on") => {
                self.set_power(bus, dev, OUT_ENGINE_POWER, true);
            }
            ("engine", "off") => {
                self.set_power(bus, dev, OUT_ENGINE_POWER, false);
            }
            ("handlebar", "lock") => {
                if self.steering_close_allowed(dev) { self.lock_handlebar(bus, dev); }
                else { self.note("hardware:handlebar lock refused (unsafe state or motion)"); }
            },
            ("handlebar", "unlock") => { self.pulse_handlebar_lock(bus, dev, false); },
            _ => {}
        }
    }

    // -------------------------------------------------------------------- input

    /// Deliver one physical input edge (the GPIO interrupt the kernel would
    /// have raised).
    pub fn input(
        &mut self,
        line: &str,
        value: bool,
        bus: &mut Client,
        dev: &mut dyn VehicleHardware,
    ) {
        self.refresh_clock();
        self.note(format!("input:{line}={}", u8::from(value)));

        // Button PUBSUB events and synthesized gestures precede every state
        // gate: the UI's combo matcher must see presses in hop-on too
        // (`system.go:1085-1123`).
        if !matches!(
            line,
            IN_HANDLEBAR_LOCK_SENSOR | IN_SEATBOX_LOCK_SENSOR | IN_KICKSTAND | IN_48V_DETECT
        ) {
            self.gesture_change(line, value, bus);
        }
        if matches!(
            line,
            IN_HORN_BUTTON | IN_SEATBOX_BUTTON | IN_BRAKE_LEFT | IN_BRAKE_RIGHT
        ) {
            self.publish_button_edge(line, value, bus);
        }

        // Hop-on family: publish the level, drop every hardware side effect.
        if matches!(
            self.state,
            VehicleState::HopOn | VehicleState::HopOnLearning
        ) {
            if matches!(line, IN_BLINKER_LEFT | IN_BLINKER_RIGHT) {
                self.publish_button_edge(line, value, bus);
            }
            if line != IN_HANDLEBAR_POSITION {
                self.publish_input_level(line, value, bus);
            }
            return;
        }

        // In standby the physical buttons are inert (`handleInputChange`).
        if self.state == VehicleState::Standby
            && matches!(
                line,
                IN_HORN_BUTTON
                    | IN_SEATBOX_BUTTON
                    | IN_BRAKE_LEFT
                    | IN_BRAKE_RIGHT
                    | IN_BLINKER_LEFT
                    | IN_BLINKER_RIGHT
            )
        {
            self.note("input:ignored-in-standby");
            return;
        }

        match line {
            IN_KICKSTAND => {
                let wire = if value { "down" } else { "up" };
                // Publish kickstand changes only outside stand-by.
                if self.state != VehicleState::Standby {
                    self.note(format!("bus:vehicle.kickstand={wire}"));
                    let _ =
                        bus.state_push(StateKey::Vehicle, &[("kickstand".into(), Val::Text(wire.into()))]);
                }
                self.reset_auto_standby(bus);

                if value {
                    let remaining = self
                        .rtd_entry_ms
                        .filter(|_| self.state == VehicleState::ReadyToDrive)
                        .map(|entry| (entry + self.cfg.park_debounce_ms).saturating_sub(self.now));
                    match remaining {
                        Some(ms) if ms > 0 => {
                            // Defer instead of dropping, so a quick flip is never
                            // lost; re-read the line when the window closes.
                            self.note(format!("timer:park-debounce={ms}"));
                            self.park_debounce_at = Some(self.now + ms);
                        }
                        _ => {
                            self.dispatch(Event::KickstandDown, bus, dev);
                        }
                    }
                } else {
                    if self.lock_close_active { self.write_output(dev, OUT_HANDLEBAR_LOCK_CLOSE, false); }
                    self.cancel_handlebar_lock();
                    self.dispatch(Event::KickstandUp, bus, dev);
                }
            }

            IN_SEATBOX_BUTTON => {
                if value {
                    self.reset_auto_standby(bus);
                    self.dispatch(Event::SeatboxButton, bus, dev);
                }
                self.publish_input_level(line, value, bus);
            }

            IN_BRAKE_LEFT | IN_BRAKE_RIGHT => {
                let (mut l, mut r) = self.brake_states(dev);
                // The event may precede the current kernel snapshot when two
                // edges were queued. Preserve this edge for brake actuation.
                if line == IN_BRAKE_LEFT { l = value; } else { r = value; }
                if l || r {
                    self.reset_auto_standby(bus);
                }
                // LED cue 4 on the first press, cue 5 when the last one goes.
                // Menu navigation taps skip the on-cue while parked.
                let other_held = if line == IN_BRAKE_LEFT { r } else { l };
                let suppress_on_cue = self.menu_open && self.state == VehicleState::Parked;
                if value && !other_held && !suppress_on_cue {
                    self.cue(dev, CUE_BRAKE_OFF_TO_ON);
                } else if !value && !l && !r {
                    self.cue(dev, CUE_BRAKE_ON_TO_OFF);
                }
                // Engine brake follows the levers in drive, stays engaged
                // everywhere else.
                let engaged = if self.state == VehicleState::ReadyToDrive {
                    l || r
                } else {
                    true
                };
                self.write_output_faulted(bus, dev, OUT_ENGINE_BRAKE, engaged);
                self.publish_input_level(line, value, bus);

                if l && r {
                    self.dispatch(Event::BrakesPressed, bus, dev);
                } else {
                    self.dispatch(Event::BrakesReleased, bus, dev);
                }
            }

            IN_BLINKER_LEFT | IN_BLINKER_RIGHT => {
                // Active states are parked, drive, waiting-seatbox and every
                // hibernation substate (`system.go:1159-1178`).
                let active = matches!(
                    self.state,
                    VehicleState::Parked
                        | VehicleState::ReadyToDrive
                        | VehicleState::WaitingSeatbox
                        | VehicleState::HibernationInitialHold
                        | VehicleState::HibernationAwaitingConfirm
                        | VehicleState::HibernationSeatbox
                        | VehicleState::HibernationConfirm
                );
                if !active {
                    self.note("input:blinker-ignored");
                    return;
                }
                self.blinker_change(line, value, bus, dev);
            }

            IN_HORN_BUTTON => {
                // The output follows the button only when the mode allows it
                // and an open lid is not resting on it; the level is always
                // published (`system.go:1221-1230`).
                let allowed = self.horn_allowed() && !self.seatbox_blocks_horn(dev);
                self.write_output(dev, OUT_HORN, value && allowed);
                self.publish_input_level(line, value, bus);
            }

            IN_HANDLEBAR_LOCK_SENSOR => {
                self.handlebar_unlocked = value;
                let wire = if value { "unlocked" } else { "locked" };
                self.note(format!("bus:vehicle.handlebar.lock-sensor={wire}"));
                let _ = bus.state_push(
                    StateKey::Vehicle,
                    &[("handlebar:lock-sensor".into(), Val::Text(wire.into()))],
                );
            }

            IN_HANDLEBAR_POSITION => {
                if self.handlebar_lock_window_at.is_some() {
                    // While the positioning window is active, handlebar
                    // position triggers a lock attempt without publishing.
                    if value {
                        self.note("handlebar: bars reached the detent");
                        self.lock_handlebar_attempt(bus, dev);
                    }
                    return;
                }
                self.publish_input_level(line, value, bus);
                if value
                    && matches!(
                        self.state,
                        VehicleState::Parked | VehicleState::ReadyToDrive
                    )
                {
                    let unlocked = self.read(dev, IN_HANDLEBAR_LOCK_SENSOR);
                    self.handlebar_unlocked = unlocked;
                    if !unlocked {
                        self.unlock_handlebar(bus, dev);
                    }
                }
            }

            IN_SEATBOX_LOCK_SENSOR => {
                self.publish_input_level(line, value, bus);
                if value {
                    self.dispatch(Event::SeatboxClosed, bus, dev);
                }
            }

            IN_48V_DETECT => self.publish_input_level(line, value, bus),

            _ => {}
        }
    }

    /// `PublishButtonEvent` for the channels `handleInputChange` emits
    /// (`system.go:1085-1105`).
    fn publish_button_edge(&mut self, line: &str, value: bool, bus: &mut Client) {
        let event = match line {
            IN_HORN_BUTTON => format!("horn:{}", on_off(value)),
            IN_SEATBOX_BUTTON => format!("seatbox:{}", on_off(value)),
            IN_BRAKE_LEFT => format!("brake:left:{}", on_off(value)),
            IN_BRAKE_RIGHT => format!("brake:right:{}", on_off(value)),
            IN_BLINKER_LEFT => format!("blinker:left:{}", on_off(value)),
            IN_BLINKER_RIGHT => format!("blinker:right:{}", on_off(value)),
            _ => return,
        };
        self.note(format!("bus:topic:buttons={event}"));
        let _ = bus.topic_publish(TOPIC_BUTTONS, event.as_bytes(), TOPIC_MAX_LEN);
    }

    /// `gestureDetector.OnChange` (`input_gestures.go`): press/release edges
    /// become tap/long-tap/hold/double-tap events on `input-events`.
    fn gesture_change(&mut self, line: &str, pressed: bool, bus: &mut Client) {
        let name = match line {
            IN_BRAKE_LEFT => "brake:left",
            IN_BRAKE_RIGHT => "brake:right",
            IN_SEATBOX_BUTTON => "seatbox",
            IN_HORN_BUTTON => "horn",
            _ => return,
        };
        let mut was_pressed = false;
        let (mut long_fired, mut hold_fired, mut doubled) = (false, false, false);
        {
            let g = self.gestures.entry(name.to_string()).or_default();
            if pressed {
                g.pressed = true;
                g.long_at = Some(self.now + T_GESTURE_LONG_TAP);
                g.hold_at = Some(self.now + T_GESTURE_HOLD);
                g.long_fired = false;
                g.hold_fired = false;
            } else {
                was_pressed = g.pressed;
                g.pressed = false;
                g.long_at = None;
                g.hold_at = None;
                long_fired = g.long_fired;
                hold_fired = g.hold_fired;
                doubled = g
                    .last_tap_at
                    .map(|at| self.now.saturating_sub(at) <= T_GESTURE_DOUBLE_TAP)
                    .unwrap_or(false);
            }
        }
        if pressed {
            self.emit_gesture(bus, name, "press");
            return;
        }
        if !was_pressed {
            return;
        }
        self.emit_gesture(bus, name, "release");
        if long_fired || hold_fired {
            return;
        }
        self.emit_gesture(bus, name, "tap");
        if doubled {
            if let Some(g) = self.gestures.get_mut(name) {
                g.last_tap_at = None;
            }
            self.emit_gesture(bus, name, "double-tap");
        } else if let Some(g) = self.gestures.get_mut(name) {
            g.last_tap_at = Some(self.now);
        }
    }

    fn emit_gesture(&mut self, bus: &mut Client, name: &str, gesture: &str) {
        let event = format!("{name}:{gesture}");
        self.note(format!("bus:topic:{TOPIC_INPUT_EVENTS}={event}"));
        let _ = bus.topic_publish(TOPIC_INPUT_EVENTS, event.as_bytes(), TOPIC_MAX_LEN);
    }

    /// Fire the gesture timers due at `due` (long-tap at 800 ms, hold at 3 s).
    fn fire_gestures(&mut self, due: u64, bus: &mut Client) {
        let names: Vec<String> = self
            .gestures
            .iter()
            .filter(|(_, g)| g.long_at == Some(due) || g.hold_at == Some(due))
            .map(|(n, _)| n.clone())
            .collect();
        for name in names {
            let (long, hold) = {
                let g = self.gestures.get_mut(&name).expect("gesture entry");
                let long = g.long_at == Some(due) && g.pressed;
                if g.long_at == Some(due) {
                    g.long_at = None;
                    if long {
                        g.long_fired = true;
                        // A long press between taps breaks the double-tap window.
                        g.last_tap_at = None;
                    }
                }
                let hold = g.hold_at == Some(due) && g.pressed;
                if g.hold_at == Some(due) {
                    g.hold_at = None;
                    if hold {
                        g.hold_fired = true;
                        g.last_tap_at = None;
                    }
                }
                (long, hold)
            };
            if long {
                self.emit_gesture(bus, &name, "long-tap");
            }
            if hold {
                self.emit_gesture(bus, &name, "hold");
            }
        }
    }

    fn publish_input_level(&mut self, line: &str, value: bool, bus: &mut Client) {
        let (field, wire) = match line {
            IN_BRAKE_LEFT => ("brake:left", on_off(value)),
            IN_BRAKE_RIGHT => ("brake:right", on_off(value)),
            IN_KICKSTAND => ("kickstand", if value { "down" } else { "up" }),
            IN_SEATBOX_BUTTON => ("seatbox:button", on_off(value)),
            IN_HORN_BUTTON => ("horn:button", on_off(value)),
            IN_SEATBOX_LOCK_SENSOR => ("seatbox:lock", if value { "closed" } else { "open" }),
            IN_HANDLEBAR_POSITION => (
                "handlebar:position",
                if value { "on-place" } else { "off-place" },
            ),
            IN_48V_DETECT => ("main-power", on_off(value)),
            IN_BLINKER_LEFT | IN_BLINKER_RIGHT => {
                let pos = if line == IN_BLINKER_LEFT {
                    "left"
                } else {
                    "right"
                };
                ("blinker:switch", if value { pos } else { "off" })
            }
            _ => return,
        };
        self.note(format!("bus:vehicle.{field}={wire}"));
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[(field.to_string(), Val::Text(wire.to_string()))],
        );
    }

    fn brake_states(&mut self, dev: &mut dyn VehicleHardware) -> (bool, bool) {
        let l = self.read(dev, IN_BRAKE_LEFT);
        let r = self.read(dev, IN_BRAKE_RIGHT);
        (l, r)
    }

    fn publish_brakes(&mut self, bus: &mut Client, l: bool, r: bool) {
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[
                ("brake:left".into(), Val::Text(on_off(l).into())),
                ("brake:right".into(), Val::Text(on_off(r).into())),
            ],
        );
    }

    // ------------------------------------------------------------------ blinker

    fn blinker_change(
        &mut self,
        channel: &str,
        value: bool,
        bus: &mut Client,
        dev: &mut dyn VehicleHardware,
    ) {
        // The other switch's *current* level: the harness drives it through the
        // same facade the service reads.
        let (left, right) = if channel == IN_BLINKER_LEFT {
            (value, self.read(dev, IN_BLINKER_RIGHT))
        } else {
            (self.read(dev, IN_BLINKER_LEFT), value)
        };

        let prev = self.blinker;
        let (state, cue) = match (left, right) {
            (true, true) => (Blinker::Both, CUE_BLINK_BOTH),
            (false, true) => (Blinker::Right, CUE_BLINK_RIGHT),
            (true, false) => (Blinker::Left, CUE_BLINK_LEFT),
            (false, false) => (Blinker::Off, CUE_BLINK_NONE),
        };
        if state == prev && state != Blinker::Off {
            self.publish_button_edge(channel, value, bus);
            return;
        }
        self.blinker = state;
        self.blinker_tick_at = None;

        if state == Blinker::Off {
            self.cue(dev, cue);
            self.dbc_led_stop(dev);
            self.blinker_start_ms = 0;
            let _ = bus.state_push(
                StateKey::Vehicle,
                &[("blinker:switch".into(), Val::Text("off".into()))],
            );
            self.publish_button_edge(channel, value, bus);
            let _ = bus.state_push(
                StateKey::Vehicle,
                &[("blinker:state".into(), Val::Text("off".into()))],
            );
            return;
        }

        // Switching between active blinker sides (e.g. Left <-> Right or
        // Both -> Left) must clear the previous side's channels first so the
        // old and new fades never overlap.
        if prev != Blinker::Off && prev != state {
            self.cue(dev, CUE_BLINK_NONE);
        }
        self.blinker_start_ms = self.now;
        self.cue(dev, cue);
        self.dbc_led_begin(cue, dev);
        self.blinker_tick_at = Some(self.now + self.cfg.blinker_cycle_ms);
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[(
                "blinker:switch".into(),
                Val::Text(self.blinker.wire().into()),
            )],
        );
        // The event names the *channel edge*, not the combined state, so a
        // hazard pair releasing one side still reports `blinker:right:off`.
        self.publish_button_edge(channel, value, bus);
        self.note(format!("bus:vehicle.blinker:state={}", self.blinker.wire()));
        // `SetBlinkerState` writes the anchor only for a live, non-zero start;
        // the dashboard reads a missing/zero anchor as "no phase".
        let nanos = self.wall_ms().saturating_mul(1_000_000);
        if nanos > 0 {
            let _ = bus.state_push(
                StateKey::Vehicle,
                &[
                    (
                        "blinker:state".into(),
                        Val::Text(self.blinker.wire().into()),
                    ),
                    ("blinker:start_nanos".into(), Val::Text(nanos.to_string())),
                ],
            );
        } else {
            let _ = bus.state_push(
                StateKey::Vehicle,
                &[(
                    "blinker:state".into(),
                    Val::Text(self.blinker.wire().into()),
                )],
            );
        }
    }

    fn blinker_off(&mut self, dev: &mut dyn VehicleHardware, bus: &mut Client) {
        if self.blinker == Blinker::Off {
            return;
        }
        self.blinker = Blinker::Off;
        self.blinker_tick_at = None;
        self.dbc_led_stop(dev);
        self.blinker_start_ms = 0;
        self.cue(dev, CUE_BLINK_NONE);
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[
                ("blinker:switch".into(), Val::Text("off".into())),
                ("blinker:state".into(), Val::Text("off".into())),
            ],
        );
    }

    fn restore_blinker(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        if self.read(dev, IN_BLINKER_LEFT) {
            self.blinker_change(IN_BLINKER_LEFT, true, bus, dev);
        } else if self.read(dev, IN_BLINKER_RIGHT) {
            self.blinker_change(IN_BLINKER_RIGHT, true, bus, dev);
        }
    }

    fn blinker_request(&mut self, state: &str, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        match state {
            "off" => {
                self.blinker = Blinker::Off;
                self.blinker_tick_at = None;
                self.dbc_led_stop(dev);
                self.blinker_start_ms = 0;
                self.cue(dev, CUE_BLINK_NONE);
                let _ = bus.state_push(
                    StateKey::Vehicle,
                    &[("blinker:state".into(), Val::Text("off".into()))],
                );
            }
            "left" | "right" | "both" => {
                let (b, cue) = match state {
                    "left" => (Blinker::Left, CUE_BLINK_LEFT),
                    "right" => (Blinker::Right, CUE_BLINK_RIGHT),
                    _ => (Blinker::Both, CUE_BLINK_BOTH),
                };
                if self.blinker == b {
                    return;
                }
                if self.blinker != Blinker::Off {
                    self.cue(dev, CUE_BLINK_NONE);
                }
                self.blinker = b;
                self.blinker_start_ms = self.now;
                self.cue(dev, cue);
                self.dbc_led_begin(cue, dev);
                self.blinker_tick_at = Some(self.now + self.cfg.blinker_cycle_ms);
                let nanos = self.wall_ms().saturating_mul(1_000_000);
                let mut fields = vec![
                    ("blinker:switch".into(), Val::Text(state.into())),
                    ("blinker:state".into(), Val::Text(state.into())),
                ];
                if nanos > 0 {
                    fields.push(("blinker:start_nanos".into(), Val::Text(nanos.to_string())));
                }
                let _ = bus.state_push(StateKey::Vehicle, &fields);
            }
            _ => {}
        }
    }

    /// Load the fade/cue library from the shipped directories. The binary does
    /// this once at start; a missing tree leaves the square fallback in place.
    pub fn load_led_curves(&mut self) {
        self.led_curves = led_curves::CurveLibrary::load_default();
    }

    /// Load from explicit directories (tests, and a board with a different
    /// curve root).
    #[cfg(test)]
    pub fn load_led_curves_from(&mut self, fades_dir: &Path, cues_dir: &Path) {
        self.led_curves = led_curves::CurveLibrary::load_from_dirs(fades_dir, cues_dir);
    }

    /// Arm the DBC mirror for a blinker run. Captures the setting at start and
    /// writes the first sample immediately, so a run that starts disabled stays
    /// silent even if the setting turns on mid-cycle.
    fn dbc_led_begin(&mut self, cue: u8, dev: &mut dyn VehicleHardware) {
        // Write 0 before starting the replacement run so a mid-run setting
        // disable cannot leave the chip latched at the last brightness. Unarmed
        // runs make this a no-op.
        self.dbc_led_stop(dev);
        self.dbc_led_at = None;
        self.dbc_led_last = None;
        self.dbc_led_fade = self.led_curves.first_fade_for_cue(i32::from(cue)).cloned();
        self.dbc_led_color = if self.blinker == Blinker::Both {
            "blinker_red"
        } else {
            "blinker_green"
        };
        self.dbc_led_run = self.dbc_blinker_led;
        if !self.dbc_led_run {
            return;
        }
        // Always write the first sample immediately, even when it is zero.
        let brightness = self.dbc_led_brightness();
        self.dbc_led_write(dev, brightness);
        self.dbc_led_at = Some(self.now + T_DBC_LED_SAMPLE);
    }

    /// Write the single off sample when a run stops. Runs that never armed
    /// (setting disabled at start) write nothing at all.
    fn dbc_led_stop(&mut self, dev: &mut dyn VehicleHardware) {
        self.dbc_led_at = None;
        self.dbc_led_fade = None;
        let armed = self.dbc_led_run;
        self.dbc_led_run = false;
        self.dbc_led_last = None;
        if !armed {
            return;
        }
        self.dbc_led_write(dev, 0);
    }

    /// The brightness for the current cycle position: the cue's first fade
    /// with gamma squaring (`(duty * duty * 255) as u8`), or a 50% square wave
    /// fallback when no curve file is loaded.
    fn dbc_led_brightness(&self) -> u8 {
        let cycle = self.cfg.blinker_cycle_ms.max(1);
        let position = self.now.saturating_sub(self.blinker_start_ms) % cycle;
        match &self.dbc_led_fade {
            Some(fade) => led_curves::gamma_brightness(fade.duty_at(position)),
            None if position < cycle / 2 => 255,
            None => 0,
        }
    }

    fn dbc_led_write(&mut self, dev: &mut dyn VehicleHardware, brightness: u8) {
        self.note(format!("dbc_led:{}={brightness}", self.dbc_led_color));
        self.dbc_led_last = Some(brightness);
        if let Err(e) = dev.set_dbc_led(self.dbc_led_color, brightness) {
            if !self.dbc_led_warned {
                self.dbc_led_warned = true;
                log::warn!("DBC LED unavailable; blinker mirror continues without it: {e:?}");
            }
        }
    }

    // ------------------------------------------------------------------ watchers

    /// Diff the watched bus keys and dispatch change events.
    #[cfg(any(test, feature = "test-support"))]
    pub fn pump(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        self.observe_motion(bus);
        self.maintain_hardware(bus, dev);
        for part in 1..=7 { self.pump_part(part, bus, dev); }
        if let Err(e) = self.trip.pump(bus) { log::warn!("trip: pump: {e}"); }
    }

    fn maintain_hardware(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        self.refresh_clock();
        if self.lock_close_active && !self.steering_close_allowed(dev) {
            self.cancel_unsafe_close(bus, dev);
        }
        let ready = dev.ready();
        if self.hardware_ready != Some(ready) {
            self.hardware_ready = Some(ready);
            if ready { log::info!("mandatory vehicle hardware ready"); }
            else { log::error!("mandatory vehicle hardware unavailable; propulsion inhibited"); }
            let _ = bus.state_push(StateKey::Vehicle, &[("hardware:ready".into(), Val::Bool(ready))]);
            if !ready {
                self.write_output(dev, OUT_ENGINE_BRAKE, true);
                let _ = bus.fault_raise(FAULT_GROUP, "9", "mandatory vehicle hardware unavailable"); }
            else { let _ = bus.fault_clear(FAULT_GROUP, "9"); }
        }
        self.reconcile_pulse_hold(bus, dev);
        self.finish_engine_poweroff(bus, dev);

    }

    /// One fair slice of bus work. Production repeats slices only within its
    /// total work budget, polling physical inputs and coils between budgets.
    /// A saturated broker cannot starve later watchers or command queues.
    pub fn work_step(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) -> bool {
        self.maintain_hardware(bus, dev);
        let part = self.work_cursor;
        match part {
            0 => self.observe_motion(bus),
            1..=7 => self.pump_part(part, bus, dev),
            8 => {
                if self.trip_work_step(bus) {
                    // A scheduling yield keeps the logical operation here.
                    // The main loop still polls inputs/timers before retrying.
                    return false;
                }
            },
            _ => {
                let q = COMMAND_QUEUES[part - 9];
                if let Ok(Some((origin, payload))) = bus.queue_receive_tagged(q, 1) {
                    self.command(q, origin, &String::from_utf8_lossy(&payload), bus, dev);
                }
            }
        }
        self.work_cursor = (self.work_cursor + 1) % (9 + COMMAND_QUEUES.len());
        self.work_cursor == 0
    }

    fn pump_part(&mut self, part: usize, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        match part {
            1 => {
        // dashboard.ready (BOT-02/BOT-03)
        if let Ok(h) = bus.state_get(StateKey::Dashboard) {
            let ready = field_text(&h, "ready").map(|v| v == "true");
            if let Some(ready) = ready {
                if self.seen.get("dashboard:ready") != Some(&ready.to_string()) {
                    self.seen
                        .insert("dashboard:ready".into(), ready.to_string());
                    self.dashboard_ready = ready;
                    self.dispatch(
                        if ready {
                            Event::DashboardReady
                        } else {
                            Event::DashboardNotReady
                        },
                        bus,
                        dev,
                    );
                }
            }
            // `dashboard.menu-open`: brake taps navigate the menu, so the parked
            // on-cue is suppressed while it is open; closing replays it when a
            // lever is still held (`system.go:1000-1035`).
            if let Some(v) = field_text(&h, "menu-open") {
                let open = v == "true";
                if self.seen.get("dashboard:menu-open") != Some(&v) {
                    self.seen.insert("dashboard:menu-open".into(), v);
                    if self.menu_open != open {
                        self.menu_open = open;
                        if !open {
                            self.resync_brake_light(dev);
                        }
                    }
                }
            }
        }

            }
            2 => {
        // `power-manager.state` == "running": re-read every input after resume,
        // so edges the kernel masked during suspend surface (`system.go:2090`).
        if let Ok(h) = bus.state_get(StateKey::PowerManager) {
            if let Some(v) = field_text(&h, "state") {
                if self.seen.get("power-manager:state") != Some(&v) {
                    self.seen.insert("power-manager:state".into(), v.clone());
                    if v == "running" {
                        self.note("power state -> running, resyncing inputs");
                        dev.resync_inputs();
                    }
                }
            }
        }

            }
            3 => {
        // `ble.status`: a connected→disconnected edge while parked arms the
        // lock-on-disconnect countdown (`system.go:948`).
        if let Ok(h) = bus.state_get(StateKey::Ble) {
            if let Some(v) = field_text(&h, "status") {
                if self.seen.get("ble:status") != Some(&v) {
                    self.seen.insert("ble:status".into(), v.clone());
                    self.handle_ble_status(&v, bus);
                }
            }
        }

            }
            4 => {
        // keycard tap. The producer publishes the constant
        // `authentication=passed`, so the authentication value alone cannot
        // distinguish a second tap inside the 10 s TTL: the additive monotonic
        // `tap` is the edge. An older producer without `tap` falls back to the
        // value-change rule on `authentication`.
        if let Ok(h) = bus.state_get(StateKey::Keycard) {
            let auth = field_text(&h, "authentication");
            match field_text(&h, "tap") {
                Some(tap) => {
                    if let Some(v) = auth {
                        self.seen.insert("keycard:authentication".into(), v);
                    }
                    if self.seen.get("keycard:tap") != Some(&tap) {
                        self.seen.insert("keycard:tap".into(), tap);
                        self.keycard_tap(bus, dev);
                    }
                }
                None => {
                    if let Some(v) = auth {
                        if self.seen.get("keycard:authentication") != Some(&v) {
                            self.seen.insert("keycard:authentication".into(), v);
                            self.keycard_tap(bus, dev);
                        }
                    }
                }
            }
        }

            }
            5 => {
        // system keycard pairing counts feed the usb0 gate.
        self.refresh_keycard_counts(bus);

            }
            6 => {
        // settings (the schema is a broker capability; only changed keys act).
        if let Ok(s) = bus.state_get(StateKey::Settings) {
            let watched = [
                S_AUTO_STANDBY,
                S_BRAKE_HIBERNATION,
                S_OPEN_SEATBOX_ON_UNLOCK,
                S_ONBOARDING_COMPLETED,
                S_USB0_POLICY,
                S_LOCK_ON_BLE_DISCONNECT,
                S_HORN_ENABLE,
                S_HORN_SEATBOX_OPEN,
                S_HANDLEBAR_UNLOCKED,
                S_DBC_BLINKER_LED,
            ];
            let mut changed: Vec<(&str, String)> = Vec::new();
            for k in watched {
                if let Some(v) = field_text(&s, k) {
                    if self.seen.get(k) != Some(&v) {
                        self.seen.insert(k.to_string(), v.clone());
                        changed.push((k, v));
                    }
                }
            }
            for (k, v) in changed {
                self.note(format!("settings:{k}={v}"));
                match k {
                    S_AUTO_STANDBY => {
                        let old = self.auto_standby_seconds;
                        if let Ok(secs) = v.parse::<u32>() {
                            self.auto_standby_seconds = secs;
                            // Parked only, and only when the value actually
                            // changed (`handleSettingsUpdate`).
                            if self.state == VehicleState::Parked {
                                if secs == 0 {
                                    self.cancel_auto_standby(bus);
                                } else if old != secs {
                                    self.arm_auto_standby(bus, u64::from(secs) * 1_000);
                                }
                            }
                        }
                    }
                    S_OPEN_SEATBOX_ON_UNLOCK => self.open_seatbox_on_unlock = v == "true",
                    S_ONBOARDING_COMPLETED => {
                        let was = self.onboarding_completed;
                        self.onboarding_completed = v == "true";
                        self.reapply_usb0_gate(bus, dev);
                        if self.state == VehicleState::Parked {
                            if !self.onboarding_completed {
                                self.cancel_auto_standby(bus);
                            } else if !was && self.auto_standby_seconds > 0 {
                                self.arm_auto_standby(
                                    bus,
                                    u64::from(self.auto_standby_seconds) * 1_000,
                                );
                            }
                        }
                    }
                    S_USB0_POLICY => {
                        // Anything but `always-on`/`auto` falls back to `auto`.
                        self.usb0_policy = if v == "always-on" { v } else { "auto".into() };
                        // `handleSettingsUpdate` applies the new policy to the
                        // link immediately, not on the next rail change.
                        self.reapply_usb0_gate(bus, dev);
                    }
                    // The gate is on the FSM entry transition, so a mid-sequence
                    // disable still lets `brakes-released` cancel the hold.
                    S_BRAKE_HIBERNATION => self.apply_brake_hibernation(&v),
                    S_LOCK_ON_BLE_DISCONNECT => {
                        self.lock_on_ble_disconnect_seconds =
                            v.parse::<i64>().map(clamp_lock_on_disconnect).unwrap_or(0);
                    }
                    S_HORN_ENABLE => self.apply_horn_enable(&v),
                    S_HORN_SEATBOX_OPEN => self.horn_when_seatbox_open = v == "true",
                    S_HANDLEBAR_UNLOCKED => self.apply_handlebar_override(bus, dev, v == "true"),
                    S_DBC_BLINKER_LED => self.dbc_blinker_led = v == "enabled",
                    _ => {}
                }
            }
        }

            }
            7 => {
        // `ota` — the OTA pub/sub watcher (`core/system.go:196`): any `:dbc`
        // field change resets the DBC update watchdog, and a `heartbeat:dbc`
        // latches the short timeout.
        if let Ok(h) = bus.state_get(StateKey::Ota) {
            let mut changed: Vec<String> = Vec::new();
            for f in h.keys() {
                if !f.ends_with(OTA_DBC_SUFFIX) {
                    continue;
                }
                if let Some(v) = field_text(&h, f) {
                    let key = format!("ota:{f}");
                    if self.seen.get(&key) != Some(&v) {
                        self.seen.insert(key, v);
                        changed.push(f.clone());
                    }
                }
            }
            for f in changed {
                self.note(format!("ota:{f}=changed"));
                self.reset_dbc_watchdog(&f);
            }
        }

            }
            _ => {}
        }
    }

    /// A keycard tap: three taps within the window while a brake is held is the
    /// force-standby gesture, anything else is a plain auth.
    fn keycard_tap(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        if !self.keycard_tapped
            || self.now.saturating_sub(self.keycard_last_tap_ms) > T_KEYCARD_TAP_WINDOW
        {
            self.keycard_taps = 1;
        } else {
            self.keycard_taps += 1;
        }
        self.keycard_tapped = true;
        self.keycard_last_tap_ms = self.now;

        let (l, r) = self.brake_states(dev);
        if self.keycard_taps >= KEYCARD_FORCE_STANDBY_TAPS {
            self.keycard_taps = 0;
            if l || r {
                self.note("keycard:force-standby gesture");
                self.dispatch(Event::ForceLock, bus, dev);
                return;
            }
        }
        self.dispatch(Event::KeycardAuth, bus, dev);
    }

    // ----------------------------------------------------------------- commands

    /// Drain every pending command from the queues the service consumes, the
    /// way its `BRPOP` loop would have. Non-blocking (1 ms deadline) so a
    /// scenario never sleeps: when a queue is empty the broker answers
    /// immediately with a deadline error.
    #[cfg(any(test, feature = "test-support"))]
    pub fn drain_commands(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        const NONBLOCKING_MS: u64 = 1;
        let mut remaining = 32;
        for q in COMMAND_QUEUES {
            while remaining > 0 {
                let Ok(Some((origin, payload))) = bus.queue_receive_tagged(q, NONBLOCKING_MS) else {
                    break;
                };
                remaining -= 1;
                let text = String::from_utf8_lossy(&payload).into_owned();
                self.note(format!("command:{q}={text}"));
                self.command(q, origin, &text, bus, dev);
            }
        }
    }

    /// Handle one command payload from `queue`, issued by `origin`.
    ///
    /// The authorization decision lives here, at the consumer, because a
    /// producer can push any verb onto these queues without passing the CLI.
    /// Every origin goes through the same `authorize` call: a local bus client
    /// resolves to `Path::Local` (`SCOPE_ALL`), an owner-tagged remote command
    /// to the owner path, and any other remote tag to the share path carrying
    /// its declared scopes. A failed check, or a remote verb the table does not
    /// know, is dropped with a note and changes no state.
    fn command(
        &mut self,
        queue: &str,
        origin: Origin,
        payload: &str,
        bus: &mut Client,
        dev: &mut dyn VehicleHardware,
    ) {
        use scootie_access::{MethodId, Principal, Role};

        let principal = match origin {
            Origin::Local => Principal::local(bus.local_token()),
            Origin::Remote { role: ORIGIN_ROLE_OWNER, .. } => Principal::owner_path(),
            // Any other tag is a share path carrying its declared scopes; an
            // unknown role code is demoted to anonymous rather than trusted.
            Origin::Remote { role: ORIGIN_ROLE_GUEST, scopes } => {
                Principal::share_path(Role::Guest, scopes)
            }
            Origin::Remote { .. } => Principal::share_path(Role::Anonymous, 0),
        };
        match command_method(queue, payload) {
            Some(id) if scootie_access::authorize(&principal, MethodId(id)).is_ok() => {}
            Some(_) => {
                self.note(format!("command refused (scope): {queue}={payload}"));
                return;
            }
            None if principal.is_local() => {}
            None => {
                self.note(format!("command refused (unknown verb): {queue}={payload}"));
                return;
            }
        }
        log::debug!("command {queue}: {payload}");
        match queue {
            Q_STATE => match payload {
                "unlock" => {
                    if self.state == VehicleState::ShuttingDown && self.dbc_poweroff_sent {
                        // The DBC is already halting: the FSM abort is gated off,
                        // so drop any armed hibernation intent and queue the
                        // unlock for replay from standby (`redis_handlers.go`).
                        self.cancel_hibernation_request(bus);
                        self.pending_unlock = true;
                        self.note("unlock deferred until standby");
                        return;
                    }
                    self.dispatch(Event::Unlock, bus, dev);
                }
                "lock" => {
                    if !matches!(
                        self.state,
                        VehicleState::Parked | VehicleState::WaitingSeatbox
                    ) {
                        self.note("lock refused (not parked)");
                        return;
                    }
                    self.dispatch(Event::Lock, bus, dev);
                }
                "force-lock" => {
                    self.dispatch(Event::ForceLock, bus, dev);
                }
                "lock-hibernate" => {
                    // Compatibility entry point (`handleStateRequest`): pm-service
                    // is the admission authority, so this only forwards the manual
                    // request and leaves the FSM alone.
                    self.note("queue:scooter:power=hibernate-manual");
                    let _ = bus.queue_send(Q_POWER, b"hibernate-manual");
                }
                other if other.starts_with("prepare-hibernate:") => {
                    // The pm-service preparation handshake: it sets
                    // `power-manager.hibernate-request-id` first, then asks here.
                    // The id must still match for the vehicle to prepare; if it
                    // did not move to `shutting-down`, tell pm the preparation
                    // failed (`redis_handlers.go:109-118`).
                    let id = &other["prepare-hibernate:".len()..];
                    if id.is_empty() {
                        self.note("prepare-hibernate: missing request id");
                        return;
                    }
                    self.dispatch_payload(Event::LockHibernate, Some(id), bus, dev);
                    if self.state != VehicleState::ShuttingDown {
                        self.note(format!(
                            "queue:scooter:power=hibernate-preparation-failed:{id}"
                        ));
                        let _ = bus.queue_send(
                            Q_POWER,
                            format!("hibernate-preparation-failed:{id}").as_bytes(),
                        );
                    }
                }
                _ => {}
            },
            Q_SEATBOX => {
                if payload == "open" {
                    self.open_seatbox(bus, dev);
                }
            }
            Q_BLINKER => self.blinker_request(payload, bus, dev),
            Q_HOP_ON => {
                let target = match payload {
                    "engage" => Some((VehicleState::HopOn, Event::HopOnEngage)),
                    "engage-learning" => {
                        Some((VehicleState::HopOnLearning, Event::HopOnLearningEngage))
                    }
                    _ => None,
                };
                if let Some((want, ev)) = target {
                    if self.state == want {
                        self.note("hop-on:already engaged");
                        return;
                    }
                    if self.state != VehicleState::Parked {
                        self.note("hop-on:refused (not parked)");
                        return;
                    }
                    self.dispatch(ev, bus, dev);
                } else if payload == "release" {
                    if !matches!(
                        self.state,
                        VehicleState::HopOn | VehicleState::HopOnLearning
                    ) {
                        self.note("hop-on:release ignored (not engaged)");
                        return;
                    }
                    self.dispatch(Event::HopOnRelease, bus, dev);
                }
            }
            Q_HORN => {
                // `handleHornRequest` (`redis_handlers.go:25`): an `on` is
                // silently refused when the mode (or the open-seatbox gate)
                // disallows it; `off` always reaches the line.
                if payload == "on" && !self.horn_allowed() {
                    self.note("horn:request denied (mode)");
                    return;
                }
                self.write_output(dev, OUT_HORN, payload == "on");
            }
            Q_LED_CUE => match payload.parse::<u8>() {
                Ok(cue) => self.cue(dev, cue),
                Err(_) => self.note(format!("led-cue: invalid payload {payload:?}")),
            },
            Q_LED_FADE => {
                // `handleLedFadeRequest`: `channel:index`.
                let mut parts = payload.split(':');
                match (parts.next(), parts.next(), parts.next()) {
                    (Some(ch), Some(fade), None) => match (ch.parse::<u8>(), fade.parse::<u8>()) {
                        (Ok(ch), Ok(fade)) => {
                            self.note(format!("fade:{ch}:{fade}"));
                            let _ = dev.play_fade(ch, fade);
                        }
                        _ => self.note(format!("led-fade: invalid payload {payload:?}")),
                    },
                    _ => self.note(format!("led-fade: invalid payload {payload:?}")),
                }
            }
            Q_UPDATE => match payload {
                // The DBC's updater brackets its install with `start-dbc` /
                // `complete-dbc`, driving the flag and watchdog without
                // changing the FSM state.
                CMD_UPDATE_START_DBC => {
                    self.dbc_update_start(bus, dev);
                }
                CMD_UPDATE_COMPLETE_DBC => {
                    self.dbc_update_complete(bus, dev);
                }
                // Unknown or non-DBC update payloads are ignored.
                _ => self.note("update:ignored payload"),
            },
            Q_HARDWARE => self.hardware_request(payload, bus, dev),
            _ => {}
        }
    }

    // ------------------------------------------------------------------- timers

    /// Fire every timer due at or before `now`, in deadline order.
    #[cfg(any(test, feature = "test-support"))]
    pub fn advance_to(&mut self, now: u64, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        if self.realtime { self.advance_realtime(bus, dev); return; }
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
    pub fn advance_realtime(&mut self, bus: &mut Client, dev: &mut dyn VehicleHardware) {
        self.refresh_clock();
        if self.lock_close_active && !self.steering_close_allowed(dev) {
            self.cancel_unsafe_close(bus, dev);
        }
        while let Some(due) = self.next_deadline() {
            if due > self.now { break; }
            self.fire(due, bus, dev);
            self.refresh_clock();
        }
        self.reconcile_pulse_hold(bus, dev);
        self.finish_engine_poweroff(bus, dev);
        // Optional trip work runs only in its fair work slice, never in the
        // timer/coil pass (which also runs after the bus budget is exhausted).
    }

    fn trip_work_step(&mut self, bus: &mut Client) -> bool {
        if self.now < self.trip_work_at { return false; }
        let wall = self.wall_ms() as i64;
        self.trip_work_at = self.now.saturating_add(100);
        let result = if !self.trip.started() {
            self.trip.start_step(wall, bus)
        } else {
            self.trip.advance_to(wall, bus);
            self.trip.pump_step(bus)
        };
        match result {
            Ok(()) => self.trip_work_failed = false,
            Err(error) if Client::is_work_budget_exhausted(&error) => {
                self.trip_work_at = self.now;
                return true;
            }
            Err(error) => {
                self.trip_work_at = self.now.saturating_add(1_000);
                if !self.trip_work_failed {
                    log::warn!("trip work deferred; retrying after 1 s: {error}");
                }
                self.trip_work_failed = true;
            }
        }
        false
    }

    #[cfg(any(test, feature = "test-support"))]
    fn advance_trip(&mut self, bus: &mut Client) {
        let wall = self.wall_ms() as i64;
        if !self.trip.started() {
            if let Err(e) = self.trip.start(wall, bus) { log::warn!("trip: start: {e}"); }
        } else { self.trip.advance_to(wall, bus); }
    }

    fn fire(&mut self, due: u64, bus: &mut Client, dev: &mut dyn VehicleHardware) {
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
            let _ = bus.fault_raise(FAULT_GROUP, &FAULT_STEERING_LOCK_NOT_CONFIRMED.to_string(), "steering lock timed out: position or stopped proof unavailable");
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
            if self.pending_engine_poweroff { self.shutdown_at = Some(self.now + 100); }
            else { self.dispatch(Event::ShutdownTimeout, bus, dev); }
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

fn on_off(v: bool) -> &'static str {
    if v {
        "on"
    } else {
        "off"
    }
}

/// `clampLockOnDisconnect` (`system.go:1035`): negatives become 0 (off);
/// 1..min become the floor; 0 and >= min pass through.
fn clamp_lock_on_disconnect(seconds: i64) -> u32 {
    if seconds < 0 {
        return 0;
    }
    if seconds > 0 && seconds < i64::from(LOCK_ON_DISCONNECT_MIN_S) {
        return LOCK_ON_DISCONNECT_MIN_S;
    }
    seconds as u32
}

/// `outputFaultCodes` (`core/faults.go:77`): only the rails a rider or a
/// mechanic can act on are fault-reported.
fn output_fault_code(line: &str) -> Option<u8> {
    match line {
        OUT_ENGINE_POWER => Some(FAULT_ENGINE_POWER_OUTPUT),
        OUT_DASHBOARD_POWER => Some(FAULT_DASHBOARD_POWER_OUTPUT),
        OUT_ENGINE_BRAKE => Some(FAULT_ENGINE_BRAKE_OUTPUT),
        _ => None,
    }
}

impl Blinker {
    fn wire(self) -> &'static str {
        match self {
            Blinker::Off => "off",
            Blinker::Left => "left",
            Blinker::Right => "right",
            Blinker::Both => "both",
        }
    }
}

/// Remove every `power:inhibits` member whose `who` is `who` (the shared
/// `who[:type]` grammar). The producer may have written the plain block form or
/// an explicit `:block`; removing by `who` covers both, and a member this
/// service did not author is never touched under a different identity.
fn remove_inhibitors_by_who(bus: &mut Client, who: &str) {
    let Ok(members) = bus.set_all(SET_POWER_INHIBITS) else {
        return;
    };
    for member in members.iter().filter(|m| inhibitor_who(m) == who) {
        let _ = bus.set_remove(SET_POWER_INHIBITS, member);
    }
}

#[cfg(test)]
#[path = "../tests/unit/service.rs"]
mod tests;
