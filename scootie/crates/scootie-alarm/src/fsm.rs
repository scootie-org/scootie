//! The pure alarm state machine: states, events, timers and the transition
//! table.
//!
//! Nothing here touches the bus, a device or a clock: [`transition`] is a
//! function of `(state, event, flags)` and the timer set is a plain
//! `Option<u64>` array keyed by [`Timer`]. The bus side effects live in
//! [`crate::service`] — this module can be unit-tested directly without a
//! broker.

use std::collections::VecDeque;

/// The alarm FSM states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Init,
    WaitingEnabled,
    Disarmed,
    DelayArmed,
    Armed,
    TriggerLevel1Wait,
    TriggerLevel1,
    TriggerLevel2,
    WaitingMovement,
    SeatboxAccess,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Init => "init",
            State::WaitingEnabled => "waiting_enabled",
            State::Disarmed => "disarmed",
            State::DelayArmed => "delay_armed",
            State::Armed => "armed",
            State::TriggerLevel1Wait => "trigger_level_1_wait",
            State::TriggerLevel1 => "trigger_level_1",
            State::TriggerLevel2 => "trigger_level_2",
            State::WaitingMovement => "waiting_movement",
            State::SeatboxAccess => "seatbox_access",
        }
    }

    /// The `alarm.status` string this state publishes (`stateToStatus`).
    pub fn status(self) -> &'static str {
        match self {
            State::WaitingEnabled => "disabled",
            State::Disarmed => "disarmed",
            State::DelayArmed => "delay-armed",
            State::Armed => "armed",
            State::TriggerLevel1Wait | State::TriggerLevel1 => "level-1-triggered",
            State::TriggerLevel2 | State::WaitingMovement => "level-2-triggered",
            State::SeatboxAccess => "seatbox-access",
            State::Init => "unknown",
        }
    }

    /// Whether the suspend inhibitor must be held while in this state.
    ///
    /// Held in `delay_armed`, `trigger_level_1*`, `trigger_level_2`,
    /// `waiting_movement` and `seatbox_access`; **not** held in `armed`, so
    /// hibernation is allowed then.
    pub fn holds_inhibitor(self) -> bool {
        matches!(
            self,
            State::DelayArmed
                | State::TriggerLevel1Wait
                | State::TriggerLevel1
                | State::TriggerLevel2
                | State::WaitingMovement
                | State::SeatboxAccess
        )
    }
}

/// The vehicle states the alarm reacts to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VehicleState {
    Init,
    Standby,
    Parked,
    ReadyToDrive,
    WaitingSeatbox,
    ShuttingDown,
    WaitingHibernation,
    Unknown,
}

impl VehicleState {
    pub fn parse(s: &str) -> VehicleState {
        match s {
            "init" => VehicleState::Init,
            "stand-by" => VehicleState::Standby,
            "parked" => VehicleState::Parked,
            "ready-to-drive" => VehicleState::ReadyToDrive,
            "waiting-seatbox" => VehicleState::WaitingSeatbox,
            "shutting-down" => VehicleState::ShuttingDown,
            "waiting-hibernation" => VehicleState::WaitingHibernation,
            _ => VehicleState::Unknown,
        }
    }

    /// A state that disarms an armed alarm (`shouldDisarmForVehicleState`).
    pub fn disarms(self) -> bool {
        matches!(
            self,
            VehicleState::Parked | VehicleState::ReadyToDrive | VehicleState::WaitingSeatbox
        )
    }

    /// The rider is actually using the scooter; only then is a pending
    /// post-wake re-hibernate cancelled (`vehicleInUse`).
    pub fn in_use(self) -> bool {
        matches!(self, VehicleState::Parked | VehicleState::ReadyToDrive)
    }
}

/// The input source of a tamper trigger (`TriggerSource`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriggerSource {
    HandlebarLock,
    HandlebarPosition,
}

impl TriggerSource {
    pub fn as_str(self) -> &'static str {
        match self {
            TriggerSource::HandlebarLock => "handlebar_lock",
            TriggerSource::HandlebarPosition => "handlebar_position",
        }
    }

    pub fn is_handlebar(self) -> bool {
        matches!(
            self,
            TriggerSource::HandlebarLock | TriggerSource::HandlebarPosition
        )
    }
}

/// The FSM events.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    InitComplete,
    AlarmModeChanged { enabled: bool },
    HornSettingChanged { enabled: bool },
    AlarmDurationChanged { seconds: u64 },
    HairTriggerSettingChanged { enabled: bool },
    HairTriggerDurationChanged { seconds: u64 },
    L1CooldownDurationChanged { seconds: u64 },
    MotionTriggerSettingChanged { enabled: bool },
    VehicleStateChanged { state: VehicleState },
    MotionInterrupt { kind: String },
    InputTrigger { source: TriggerSource },
    RuntimeStop,
    RuntimeDisarm,
    DelayArmed,
    Level1TriggerDelay,
    Level1Cooldown,
    Level1Check,
    Level2Check,
    HandlebarSettle,
    HibernateAfterWake,
    PostAlarmCooldown,
    RuntimeDisarmTimer,
    HibernationImminent { imminent: bool },
    SeatboxOpened,
    SeatboxClosed,
    UnauthorizedSeatbox,
    HandlebarDwell,
}

impl Event {
    pub fn name(&self) -> &'static str {
        match self {
            Event::InitComplete => "init_complete",
            Event::AlarmModeChanged { .. } => "alarm_mode_changed",
            Event::HornSettingChanged { .. } => "horn_setting_changed",
            Event::AlarmDurationChanged { .. } => "alarm_duration_changed",
            Event::HairTriggerSettingChanged { .. } => "hair_trigger_setting_changed",
            Event::HairTriggerDurationChanged { .. } => "hair_trigger_duration_changed",
            Event::L1CooldownDurationChanged { .. } => "l1_cooldown_duration_changed",
            Event::MotionTriggerSettingChanged { .. } => "motion_trigger_setting_changed",
            Event::VehicleStateChanged { .. } => "vehicle_state_changed",
            Event::MotionInterrupt { .. } => "motion_interrupt",
            Event::InputTrigger { .. } => "input_trigger",
            Event::RuntimeStop => "runtime_stop",
            Event::RuntimeDisarm => "runtime_disarm",
            Event::DelayArmed => "delay_armed_timer",
            Event::Level1TriggerDelay => "level1_trigger_delay_timer",
            Event::Level1Cooldown => "level1_cooldown_timer",
            Event::Level1Check => "level1_check_timer",
            Event::Level2Check => "level2_check_timer",
            Event::HandlebarSettle => "handlebar_settle_timer",
            Event::HibernateAfterWake => "hibernate_after_wake_timer",
            Event::PostAlarmCooldown => "post_alarm_cooldown_timer",
            Event::RuntimeDisarmTimer => "runtime_disarm_timer",
            Event::HibernationImminent { .. } => "hibernation_imminent",
            Event::SeatboxOpened => "seatbox_opened",
            Event::SeatboxClosed => "seatbox_closed",
            Event::UnauthorizedSeatbox => "unauthorized_seatbox",
            Event::HandlebarDwell => "handlebar_dwell_timer",
        }
    }
}

/// The timers the machine runs. One slot each; `None` = not armed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Timer {
    DelayArmed,
    Level1TriggerDelay,
    Level1Cooldown,
    Level1Check,
    Level2Check,
    HandlebarSettle,
    HibernateAfterWake,
    PostAlarmCooldown,
    RuntimeDisarm,
    HandlebarDwell,
}

const TIMER_COUNT: usize = 10;

impl Timer {
    fn index(self) -> usize {
        self as usize
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Timer::DelayArmed => "delay_armed",
            Timer::Level1TriggerDelay => "level1_trigger_delay",
            Timer::Level1Cooldown => "level1_cooldown",
            Timer::Level1Check => "level1_check",
            Timer::Level2Check => "level2_check",
            Timer::HandlebarSettle => "handlebar_settle",
            Timer::HibernateAfterWake => "hibernate_after_wake",
            Timer::PostAlarmCooldown => "post_alarm_cooldown",
            Timer::RuntimeDisarm => "runtime_disarm",
            Timer::HandlebarDwell => "handlebar_dwell",
        }
    }

    /// The event a fired timer delivers.
    fn fire(self) -> Event {
        match self {
            Timer::DelayArmed => Event::DelayArmed,
            Timer::Level1TriggerDelay => Event::Level1TriggerDelay,
            Timer::Level1Cooldown => Event::Level1Cooldown,
            Timer::Level1Check => Event::Level1Check,
            Timer::Level2Check => Event::Level2Check,
            Timer::HandlebarSettle => Event::HandlebarSettle,
            Timer::HibernateAfterWake => Event::HibernateAfterWake,
            Timer::PostAlarmCooldown => Event::PostAlarmCooldown,
            Timer::RuntimeDisarm => Event::RuntimeDisarmTimer,
            Timer::HandlebarDwell => Event::HandlebarDwell,
        }
    }
}

/// `maxLevel2Cycles` — bound an episode so a stuck trigger cannot sound
/// indefinitely.
pub const MAX_LEVEL2_CYCLES: u32 = 6;
/// `level1TriggerDelay` — an in-progress keycard tap gets time to disarm.
pub const LEVEL1_TRIGGER_DELAY_MS: u64 = 750;
/// `handlebarSettleDelay` — the lock actuator's own edges are muted this long.
pub const HANDLEBAR_SETTLE_MS: u64 = 90_000;
/// `runtimeDisarmDuration`.
pub const RUNTIME_DISARM_MS: u64 = 8 * 60 * 60 * 1_000;
/// The post-alarm quiet window before an automatic re-arm.
pub const POST_ALARM_COOLDOWN_MS: u64 = 5 * 60 * 1_000;
/// The re-hibernate delay after a hibernate wake.
pub const HIBERNATE_AFTER_WAKE_MS: u64 = 5 * 60 * 1_000;
/// The machine's mutable inputs. Public so the scenarios/tests can observe it;
/// the service owns the single instance.
#[derive(Clone, Debug)]
pub struct Flags {
    pub alarm_enabled: bool,
    pub vehicle_standby: bool,
    pub last_vehicle_state: VehicleState,
    pub level2_cycles: u32,
    /// `alarm.duration`, seconds.
    pub alarm_duration: u64,
    pub hair_trigger_enabled: bool,
    /// `alarm.hairtrigger-duration`, seconds.
    pub hair_trigger_duration: u64,
    /// `alarm.l1-cooldown`, seconds.
    pub l1_cooldown_duration: u64,
    /// A durable motion wake is consumed once and drives safe re-hibernation.
    pub wake_from_hibernation: bool,
    pub hibernation_imminent: bool,
    pub runtime_disarmed: bool,
    pub runtime_disarm_saw_in_use: bool,
    /// Motion stays in the FSM so its wake stamp survives a disabled trigger.
    pub motion_trigger_enabled: bool,
    pub handlebar_settled: bool,
}

impl Default for Flags {
    fn default() -> Flags {
        Flags {
            alarm_enabled: false,
            vehicle_standby: false,
            last_vehicle_state: VehicleState::Unknown,
            level2_cycles: 0,
            alarm_duration: 30,
            hair_trigger_enabled: false,
            hair_trigger_duration: 3,
            l1_cooldown_duration: 15,
            wake_from_hibernation: false,
            hibernation_imminent: false,
            runtime_disarmed: false,
            runtime_disarm_saw_in_use: false,
            motion_trigger_enabled: true,
            handlebar_settled: true,
        }
    }
}

/// Whether the event is a tamper trigger (`isTamperTrigger`).
pub fn is_tamper(ev: &Event) -> bool {
    matches!(
        ev,
        Event::MotionInterrupt { .. } | Event::InputTrigger { .. }
    )
}

/// The trigger source an event publishes, if any (`triggerSourceOf`).
pub fn trigger_source(ev: &Event) -> Option<&'static str> {
    match ev {
        Event::InputTrigger { source } => Some(source.as_str()),
        Event::MotionInterrupt { .. } => Some("motion"),
        Event::UnauthorizedSeatbox => Some("seatbox"),
        _ => None,
    }
}

/// The transition table (`getTransition`). Pure: mutates only `flags`.
pub fn transition(state: State, ev: &Event, f: &mut Flags) -> State {
    match state {
        State::Init => {
            if let Event::VehicleStateChanged { state } = ev {
                f.vehicle_standby = *state == VehicleState::Standby;
            }
            if let Event::AlarmModeChanged { enabled } = ev {
                f.alarm_enabled = *enabled;
            }
            if let Event::MotionInterrupt { kind } = ev {
                if kind == "wake-hibernation" {
                    f.wake_from_hibernation = true;
                }
            }
            if let Event::InitComplete = ev {
                if f.alarm_enabled {
                    if f.vehicle_standby {
                        if f.wake_from_hibernation && f.motion_trigger_enabled {
                            return State::TriggerLevel1Wait;
                        }
                        return State::Armed;
                    }
                    return State::Disarmed;
                }
                return State::WaitingEnabled;
            }
        }

        State::WaitingEnabled => {
            if let Event::VehicleStateChanged { state } = ev {
                f.vehicle_standby = *state == VehicleState::Standby;
            }
            if let Event::AlarmModeChanged { enabled } = ev {
                if *enabled {
                    f.alarm_enabled = true;
                    return if f.vehicle_standby {
                        State::DelayArmed
                    } else {
                        State::Disarmed
                    };
                }
            }
        }

        State::Disarmed => match ev {
            Event::VehicleStateChanged { state } => {
                f.vehicle_standby = *state == VehicleState::Standby;
                if *state == VehicleState::Standby {
                    if f.runtime_disarmed {
                        if !f.runtime_disarm_saw_in_use {
                            return State::Disarmed;
                        }
                        clear_runtime_disarm(f);
                    }
                    return State::DelayArmed;
                }
            }
            Event::AlarmModeChanged { enabled: false } => {
                f.alarm_enabled = false;
                return State::WaitingEnabled;
            }
            Event::PostAlarmCooldown => {
                if f.alarm_enabled && f.vehicle_standby && !f.runtime_disarmed {
                    return State::DelayArmed;
                }
            }
            Event::RuntimeDisarmTimer => {
                if f.alarm_enabled && f.vehicle_standby {
                    return State::DelayArmed;
                }
            }
            Event::HibernationImminent { imminent: true }
                if f.alarm_enabled && f.vehicle_standby =>
            {
                return State::Armed;
            }
            _ => {}
        },

        State::DelayArmed => match ev {
            Event::DelayArmed => return State::Armed,
            Event::SeatboxOpened => return State::SeatboxAccess,
            Event::UnauthorizedSeatbox => return State::TriggerLevel2,
            Event::VehicleStateChanged { state } if state.disarms() => {
                f.vehicle_standby = false;
                return State::Disarmed;
            }
            Event::AlarmModeChanged { enabled: false } => {
                f.alarm_enabled = false;
                return State::WaitingEnabled;
            }
            Event::RuntimeDisarm => return State::Disarmed,
            _ => {}
        },

        State::Armed => match ev {
            Event::SeatboxOpened => return State::SeatboxAccess,
            Event::UnauthorizedSeatbox => return State::TriggerLevel2,
            Event::MotionInterrupt { kind } => {
                if kind == "wake-hibernation" {
                    f.wake_from_hibernation = true;
                }
                return State::TriggerLevel1Wait;
            }
            Event::InputTrigger { .. } => return State::TriggerLevel1Wait,
            Event::VehicleStateChanged { state } if state.disarms() => {
                f.vehicle_standby = false;
                return State::Disarmed;
            }
            Event::AlarmModeChanged { enabled: false } => {
                f.alarm_enabled = false;
                return State::WaitingEnabled;
            }
            Event::RuntimeDisarm => return State::Disarmed,
            _ => {}
        },

        State::TriggerLevel1Wait => match ev {
            Event::RuntimeStop => return State::Disarmed,
            Event::SeatboxOpened => return State::SeatboxAccess,
            Event::UnauthorizedSeatbox => return State::TriggerLevel2,
            Event::Level1Cooldown => return State::TriggerLevel1,
            Event::VehicleStateChanged { state } if state.disarms() => {
                f.vehicle_standby = false;
                return State::Disarmed;
            }
            Event::AlarmModeChanged { enabled: false } => {
                f.alarm_enabled = false;
                return State::WaitingEnabled;
            }
            Event::RuntimeDisarm => return State::Disarmed,
            _ => {}
        },

        State::TriggerLevel1 => match ev {
            Event::RuntimeStop => return State::Disarmed,
            Event::SeatboxOpened => return State::SeatboxAccess,
            Event::UnauthorizedSeatbox => return State::TriggerLevel2,
            Event::Level1Check => return State::DelayArmed,
            e if is_tamper(e) => return State::TriggerLevel2,
            Event::VehicleStateChanged { state } if state.disarms() => {
                f.vehicle_standby = false;
                return State::Disarmed;
            }
            Event::AlarmModeChanged { enabled: false } => {
                f.alarm_enabled = false;
                return State::WaitingEnabled;
            }
            Event::RuntimeDisarm => return State::Disarmed,
            _ => {}
        },

        State::TriggerLevel2 => match ev {
            Event::RuntimeStop => return State::Disarmed,
            Event::Level2Check => {
                if f.level2_cycles >= MAX_LEVEL2_CYCLES {
                    return State::Disarmed;
                }
                return State::WaitingMovement;
            }
            Event::VehicleStateChanged { state } if state.disarms() => {
                f.vehicle_standby = false;
                return State::Disarmed;
            }
            Event::AlarmModeChanged { enabled: false } => {
                f.alarm_enabled = false;
                return State::WaitingEnabled;
            }
            Event::RuntimeDisarm => return State::Disarmed,
            _ => {}
        },

        State::WaitingMovement => match ev {
            Event::RuntimeStop => return State::Disarmed,
            Event::Level2Check => return State::DelayArmed,
            e if is_tamper(e) => {
                f.level2_cycles += 1;
                if f.level2_cycles >= MAX_LEVEL2_CYCLES {
                    return State::Disarmed;
                }
                return State::TriggerLevel2;
            }
            Event::VehicleStateChanged { state } if state.disarms() => {
                f.vehicle_standby = false;
                return State::Disarmed;
            }
            Event::AlarmModeChanged { enabled: false } => {
                f.alarm_enabled = false;
                return State::WaitingEnabled;
            }
            Event::RuntimeDisarm => return State::Disarmed,
            _ => {}
        },

        State::SeatboxAccess => match ev {
            Event::SeatboxClosed => return State::DelayArmed,
            Event::VehicleStateChanged { state } if state.disarms() => {
                f.vehicle_standby = false;
                return State::Disarmed;
            }
            Event::AlarmModeChanged { enabled: false } => {
                f.alarm_enabled = false;
                return State::WaitingEnabled;
            }
            Event::RuntimeDisarm => return State::Disarmed,
            _ => {}
        },
    }

    state
}

/// `clearRuntimeDisarm`.
pub fn clear_runtime_disarm(f: &mut Flags) {
    if !f.runtime_disarmed {
        return;
    }
    f.runtime_disarmed = false;
    f.runtime_disarm_saw_in_use = false;
}

/// Bounded FSM event queue (drops incoming events when full).
pub struct EventQueue {
    q: VecDeque<Event>,
    cap: usize,
}

impl EventQueue {
    pub const DEFAULT_CAP: usize = 100;

    pub fn new(cap: usize) -> EventQueue {
        EventQueue {
            q: VecDeque::with_capacity(cap.min(64)),
            cap,
        }
    }

    /// Push an event, dropping it if the queue is already at capacity.
    pub fn push(&mut self, ev: Event) {
        if self.q.len() < self.cap {
            self.q.push_back(ev);
        }
    }

    pub fn pop(&mut self) -> Option<Event> {
        self.q.pop_front()
    }

    pub fn len(&self) -> usize {
        self.q.len()
    }

    pub fn is_empty(&self) -> bool {
        self.q.is_empty()
    }
}

/// The machine's timer set: one deadline slot per [`Timer`].
#[derive(Clone, Debug)]
pub struct Timers {
    slots: [Option<u64>; TIMER_COUNT],
}

impl Default for Timers {
    fn default() -> Timers {
        Timers {
            slots: [None; TIMER_COUNT],
        }
    }
}

impl Timers {
    pub fn start(&mut self, t: Timer, at_ms: u64) {
        self.slots[t.index()] = Some(at_ms);
    }

    pub fn stop(&mut self, t: Timer) {
        self.slots[t.index()] = None;
    }

    /// Disarm every timer (a stopping service owns none of them).
    pub fn clear(&mut self) {
        self.slots = [None; TIMER_COUNT];
    }

    pub fn deadline(&self, t: Timer) -> Option<u64> {
        self.slots[t.index()]
    }

    /// The earliest armed timer:
    pub fn next_deadline(&self) -> Option<u64> {
        self.slots.iter().filter_map(|d| *d).min()
    }

    /// Every timer due at or before `now`, in `(deadline, timer)` order — the
    /// deterministic firing order.
    pub fn due(&self, now: u64) -> Vec<(u64, Timer)> {
        let mut v: Vec<(u64, Timer)> = Vec::new();
        for (i, d) in self.slots.iter().enumerate() {
            if let Some(deadline) = d {
                if *deadline <= now {
                    v.push((*deadline, index_timer(i)));
                }
            }
        }
        v.sort();
        v
    }

    /// The event a due timer delivers.
    pub fn event_of(t: Timer) -> Event {
        t.fire()
    }
}

fn index_timer(i: usize) -> Timer {
    const ALL: [Timer; TIMER_COUNT] = [
        Timer::DelayArmed,
        Timer::Level1TriggerDelay,
        Timer::Level1Cooldown,
        Timer::Level1Check,
        Timer::Level2Check,
        Timer::HandlebarSettle,
        Timer::HibernateAfterWake,
        Timer::PostAlarmCooldown,
        Timer::RuntimeDisarm,
        Timer::HandlebarDwell,
    ];
    ALL[i]
}

/// Read the top-level motion kind; the engine and timestamp are informational.
pub fn parse_motion_interrupt(payload: &str) -> Option<String> {
    let envelope: serde_json::Value = serde_json::from_str(payload).ok()?;
    envelope.get("type")?.as_str().map(str::to_owned)
}

#[cfg(test)]
#[path = "../tests/unit/fsm.rs"]
mod tests;
