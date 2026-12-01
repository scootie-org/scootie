//! KERS (regen) policy and the derived regen-availability model.
//!
//! Ported from `ecu-service/kers.go` and `regen.go`. The Go controller runs on
//! goroutines, timers and an action-generation guard; here it is a pure
//! virtual-clock state machine that returns the actions to apply, so the service
//! drives every side effect in one place and nothing is stale by construction
//! (named ceiling: the generation guard exists in Go to reject callbacks computed
//! before a newer transition — impossible when the caller steps synchronously).

/// `kersEngineOnDelay` — defer the KERS write after entering ready-to-drive so
/// the ECU has time to initialize (`kers.go:11`).
pub const KERS_ENGINE_ON_DELAY_MS: u64 = 1_500;

/// A battery's reported temperature state.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[derive(Default)]
pub enum TempState {
    #[default]
    Unknown,
    Cold,
    Hot,
    Ideal,
}


pub fn parse_temp_state(s: &str) -> TempState {
    match s {
        "cold" => TempState::Cold,
        "hot" => TempState::Hot,
        "ideal" => TempState::Ideal,
        _ => TempState::Unknown,
    }
}

/// Why KERS is (not) allowed. `Unknown` is a fail-safe inhibit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KersReason {
    None,
    Cold,
    Hot,
    Unknown,
}

impl KersReason {
    /// The value kept in `engine-ecu.kers-reason-off`: the public enum stays
    /// stable, so the fail-safe `Unknown` reports as `none` on the wire
    /// (`ipc_tx.go:305-323`).
    pub fn wire(self) -> &'static str {
        match self {
            KersReason::None | KersReason::Unknown => "none",
            KersReason::Cold => "cold",
            KersReason::Hot => "hot",
        }
    }
}

pub fn reason_for_temp(temp: TempState) -> KersReason {
    match temp {
        TempState::Cold => KersReason::Cold,
        TempState::Hot => KersReason::Hot,
        TempState::Ideal => KersReason::None,
        TempState::Unknown => KersReason::Unknown,
    }
}

#[derive(Clone, Copy, Default, Debug)]
struct BatterySlot {
    active: bool,
    temp: TempState,
}

/// The two battery slots' activity and temperature, and the conservative
/// superset of their states (`battery.go:135-195`).
#[derive(Clone, Debug, Default)]
pub struct BatteryTracker {
    slots: [BatterySlot; 2],
}

impl BatteryTracker {
    pub fn set_state(&mut self, idx: usize, active: bool, temp: TempState) {
        if idx < self.slots.len() {
            self.slots[idx] = BatterySlot { active, temp };
        }
    }

    /// Two or more active batteries select the dual-battery KERS current.
    pub fn dual_active(&self) -> bool {
        self.slots.iter().filter(|s| s.active).count() >= 2
    }

    /// The conservative superset of all active batteries' temperature states:
    /// hot outranks cold, which outranks an unknown sensor, which outranks
    /// ideal. `Unknown` when no battery is active.
    pub fn active_temp_state(&self) -> TempState {
        fn precedence(t: TempState) -> u8 {
            match t {
                TempState::Hot => 4,
                TempState::Cold => 3,
                TempState::Ideal => 1,
                TempState::Unknown => 2,
            }
        }
        let mut result = TempState::Unknown;
        let mut best = 0;
        for s in &self.slots {
            if s.active && precedence(s.temp) > best {
                result = s.temp;
                best = precedence(s.temp);
            }
        }
        result
    }
}

/// Work the service applies after a state change.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct KersActions {
    pub reason: Option<KersReason>,
    pub enable: Option<bool>,
}

/// Decides when KERS may be enabled. Changes apply only while stopped and ready.
#[derive(Clone, Debug)]
pub struct KersController {
    temperature: TempState,
    reason: KersReason,
    vehicle_stopped: bool,
    ready_to_drive: bool,
    engine_ready: bool,
    settings_disabled: bool,
    enabled: bool,
    engine_on_delay_ms: u64,
    engine_ready_at: Option<u64>,
}

impl Default for KersController {
    fn default() -> Self {
        KersController::new()
    }
}

impl KersController {
    pub fn new() -> KersController {
        KersController {
            temperature: TempState::Unknown,
            reason: KersReason::Unknown,
            vehicle_stopped: true,
            ready_to_drive: false,
            engine_ready: false,
            settings_disabled: false,
            enabled: false,
            engine_on_delay_ms: KERS_ENGINE_ON_DELAY_MS,
            engine_ready_at: None,
        }
    }

    pub fn reason(&self) -> KersReason {
        self.reason
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Recompute the state and return the work to apply (`updateKersLocked`).
    fn update_locked(&mut self) -> KersActions {
        let reason = reason_for_temp(self.temperature);
        self.reason = reason;
        if !self.vehicle_stopped {
            return KersActions::default();
        }
        let mut actions = KersActions { reason: Some(reason), enable: None };
        if self.engine_ready {
            let enabled = !self.settings_disabled && reason == KersReason::None;
            self.enabled = enabled;
            actions.enable = Some(enabled);
        }
        actions
    }

    /// Arms the deferred engine-on timer only on the false-to-true edge and
    /// disables KERS immediately on the true-to-false edge (`kers.go:159-182`).
    pub fn set_ready_to_drive(&mut self, ready: bool, now: u64) -> KersActions {
        if ready == self.ready_to_drive {
            return KersActions::default();
        }
        self.ready_to_drive = ready;
        if !ready {
            self.engine_ready_at = None;
            self.engine_ready = false;
            let call_disable = self.enabled;
            self.enabled = false;
            return KersActions {
                reason: None,
                enable: if call_disable { Some(false) } else { None },
            };
        }
        self.engine_ready_at = Some(now + self.engine_on_delay_ms);
        KersActions::default()
    }

    pub fn set_temp_state(&mut self, temp: TempState) -> KersActions {
        if temp == self.temperature {
            return KersActions::default();
        }
        self.temperature = temp;
        self.update_locked()
    }

    pub fn set_settings_enabled(&mut self, enabled: bool) -> KersActions {
        let disabled = !enabled;
        if self.settings_disabled == disabled {
            return KersActions::default();
        }
        self.settings_disabled = disabled;
        self.update_locked()
    }

    pub fn update_vehicle_stopped(&mut self, stopped: bool) -> KersActions {
        if stopped == self.vehicle_stopped {
            return KersActions::default();
        }
        self.vehicle_stopped = stopped;
        if stopped {
            self.update_locked()
        } else {
            KersActions::default()
        }
    }

    /// Reconcile after the ECU reports its own KERS state (`kers.go:227-235`).
    pub fn update_ecu_kers(&mut self, ecu_enabled: bool) -> KersActions {
        if ecu_enabled && self.reason != KersReason::None {
            self.update_locked()
        } else {
            KersActions::default()
        }
    }

    /// The engine-on timer tick: once the delay since the ready edge has
    /// elapsed, mark the engine ready and recompute.
    pub fn tick(&mut self, now: u64) -> KersActions {
        if !self.ready_to_drive || self.engine_ready {
            return KersActions::default();
        }
        let Some(at) = self.engine_ready_at else {
            return KersActions::default();
        };
        if now < at {
            return KersActions::default();
        }
        self.engine_ready = true;
        self.update_locked()
    }

    /// The engine-on delay deadline, if the controller is waiting on it
    /// (idle-loop deadline).
    pub fn next_deadline(&self) -> Option<u64> {
        if self.ready_to_drive && !self.engine_ready {
            self.engine_ready_at
        } else {
            None
        }
    }
}

// --------------------------------------------------------------------- regen

/// `regenCeilingCounts` etc. are the ECU's internal FOC current-command counts
/// unless noted (`regen.go:240-263`).
const REGEN_CEILING_COUNTS: i64 = 5_719;
const REGEN_COUNT_TO_MA: i64 = 10;
const REGEN_FLOOR_COUNTS: i64 = 100;
const REGEN_VLOOP_COUNTS_PER_V: i64 = 1_875;
const REGEN_VLOOP_BAND_MV: i64 = 3_050;
/// Wheel-speed floor below which the ECU stops recuperating (near standstill).
pub const REGEN_ENGAGE_MIN_WHEEL_RPM: i64 = 90;
/// Rejects small negative current-sensor noise while treating measured charging
/// current as authoritative evidence that the ECU is recuperating.
pub const REGEN_OBSERVED_CURRENT_THRESHOLD_MA: i64 = 200;

/// The derived view of whether regen is available, why not, and how much braking
/// current the ECU is expected to allow right now.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RegenState {
    pub available: bool,
    pub reason: &'static str,
    pub expected_ma: i64,
}

/// Derive the regen envelope from the accepted EBS caps, the live pack voltage,
/// wheel speed and the KERS policy state and its reason (`regen.go:277-330`).
///
/// `wheel_rpm` is the ECU-reported speed (`Status.RPM` in `app.go:397`),
/// `v_max_mv`/`i_max_ma` the caps the ECU echoed (0 until the first EBS Status).
pub fn compute_regen(
    policy_allows: bool,
    arm_reason: KersReason,
    wheel_rpm: i64,
    v_pack_mv: i64,
    v_max_mv: i64,
    i_max_ma: i64,
) -> RegenState {
    match arm_reason {
        KersReason::Cold => return RegenState { available: false, reason: "cold", expected_ma: 0 },
        KersReason::Hot => return RegenState { available: false, reason: "hot", expected_ma: 0 },
        KersReason::Unknown => return RegenState { available: false, reason: "off", expected_ma: 0 },
        KersReason::None => {}
    }
    if !policy_allows {
        return RegenState { available: false, reason: "off", expected_ma: 0 };
    }
    if wheel_rpm < REGEN_ENGAGE_MIN_WHEEL_RPM {
        return RegenState { available: false, reason: "standstill", expected_ma: 0 };
    }
    // No accepted caps yet — assume available rather than flag a limit we cannot
    // assess.
    if v_max_mv <= 0 || i_max_ma <= 0 {
        return RegenState { available: true, reason: "none", expected_ma: 0 };
    }

    let mut authority = i_max_ma / REGEN_COUNT_TO_MA - REGEN_FLOOR_COUNTS;
    authority = authority.clamp(0, REGEN_CEILING_COUNTS);

    let envelope = if v_pack_mv <= v_max_mv {
        authority
    } else if v_pack_mv < v_max_mv + REGEN_VLOOP_BAND_MV {
        (authority - REGEN_VLOOP_COUNTS_PER_V * (v_pack_mv - v_max_mv) / 1000).max(0)
    } else {
        0
    };

    if envelope == 0 {
        return RegenState { available: false, reason: "full", expected_ma: 0 };
    }
    RegenState { available: true, reason: "none", expected_ma: envelope * REGEN_COUNT_TO_MA }
}

/// Let measured charging current override the predictive model: the ECU has
/// internal state that is not exposed on CAN, so negative current in Status1 is
/// the ground truth that regen is happening (`regen.go:337-343`).
pub fn apply_observed_regen(mut predicted: RegenState, motor_current_ma: i64) -> RegenState {
    if motor_current_ma <= -REGEN_OBSERVED_CURRENT_THRESHOLD_MA {
        predicted.available = true;
        predicted.reason = "none";
    }
    predicted
}
