//! The power-management finite state machine: states, events, per-state
//! timeouts, and a declaration-ordered transition table driven explicitly by
//! the caller's clock.

use Guard::*;

/// FSM state identifiers.
pub type StateId = &'static str;
/// FSM event identifiers.
pub type EventId = &'static str;

pub const S_RUNNING: StateId = "running";
pub const S_PRE_SUSPEND: StateId = "pre-suspend";
pub const S_SUSPEND_IMMINENT: StateId = "suspend-imminent";
pub const S_LOW_POWER_IMMINENT: StateId = "low-power-imminent";
pub const S_WAITING_INHIBITORS: StateId = "waiting-inhibitors";
pub const S_ISSUING_LOW_POWER: StateId = "issuing-low-power";

pub const EV_POWER_RUN: EventId = "power-run";
pub const EV_POWER_SUSPEND: EventId = "power-suspend";
pub const EV_POWER_HIBERNATE: EventId = "power-hibernate";
pub const EV_POWER_HIBERNATE_TIMER: EventId = "power-hibernate-timer";
pub const EV_POWER_HIBERNATE_FOR: EventId = "power-hibernate-for";
pub const EV_POWER_REBOOT: EventId = "power-reboot";
pub const EV_HIBERNATE_PREPARATION_FAILED: EventId = "hibernate-preparation-failed";
pub const EV_EXPLICIT_HIBERNATE: EventId = "explicit-hibernate";
pub const EV_VEHICLE_STATE_CHANGED: EventId = "vehicle-state-changed";
pub const EV_BATTERY_BECAME_ACTIVE: EventId = "battery-became-active";
pub const EV_BATTERY_BECAME_INACTIVE: EventId = "battery-became-inactive";
pub const EV_INHIBITORS_CHANGED: EventId = "inhibitors-changed";
pub const EV_LATE_BLOCKING_INHIBITOR: EventId = "late-blocking-inhibitor";
pub const EV_INHIBITOR_WAIT_TIMEOUT: EventId = "inhibitor-wait-timeout";
pub const EV_LAST_DITCH_CHECK: EventId = "last-ditch-check";
pub const EV_LAST_DITCH_DISABLED: EventId = "last-ditch-disabled";
pub const EV_DEFAULT_STATE_CHANGED: EventId = "default-state-changed";
pub const EV_PRE_SUSPEND_TIMEOUT: EventId = "pre-suspend-timeout";
pub const EV_SUSPEND_IMMINENT_TIMEOUT: EventId = "suspend-imminent-timeout";
pub const EV_HIBERNATION_TIMER_EXPIRED: EventId = "hibernation-timer-expired";
pub const EV_WAKEUP: EventId = "wakeup";
pub const EV_WAKEUP_RTC: EventId = "wakeup-rtc";
pub const EV_LOW_POWER_ABORTED: EventId = "low-power-aborted";
pub const EV_REEVALUATE: EventId = "reevaluate";

// Target power states.
pub const T_RUN: &str = "run";
pub const T_SUSPEND: &str = "suspend";
pub const T_HIBERNATE: &str = "hibernate";
pub const T_HIBERNATE_MANUAL: &str = "hibernate-manual";
pub const T_HIBERNATE_TIMER: &str = "hibernate-timer";
pub const T_HIBERNATE_FOR: &str = "hibernate-for";
pub const T_REBOOT: &str = "reboot";

/// Event payloads.
#[derive(Clone, Debug, PartialEq)]
pub enum Payload {
    None,
    Vehicle(String),
    Battery {
        slot: String,
        state: String,
    },
    Power {
        target: String,
        explicit: bool,
        wake_seconds: u32,
    },
    Wakeup {
        reason: String,
    },
    HibernatePrep {
        request_id: String,
        error: String,
    },
}

/// One FSM event.
#[derive(Clone, Debug)]
pub struct Event {
    pub id: EventId,
    pub payload: Payload,
}

impl Event {
    pub fn new(id: EventId) -> Event {
        Event {
            id,
            payload: Payload::None,
        }
    }
    pub fn with(id: EventId, payload: Payload) -> Event {
        Event { id, payload }
    }
    pub fn vehicle(state: impl Into<String>) -> Event {
        Event::with(EV_VEHICLE_STATE_CHANGED, Payload::Vehicle(state.into()))
    }
    pub fn power(
        id: EventId,
        target: impl Into<String>,
        explicit: bool,
        wake_seconds: u32,
    ) -> Event {
        Event::with(
            id,
            Payload::Power {
                target: target.into(),
                explicit,
                wake_seconds,
            },
        )
    }
}

/// Transition guards.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Guard {
    IsPowerCommandHigherPriority,
    CanEnterLowPowerState,
    CanAcceptExplicitHibernate,
    HasNoBlockingInhibitors,
    HasOnlyModemInhibitors,
    CanProceedPastModemWait,
    IsVehicleNotInStandby,
    IsTargetSuspend,
    IsTargetHibernate,
    IsLastDitchTriggered,
    IsLastDitchApplicableTarget,
    IsAutomaticLastDitch,
}

/// Transition actions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    None,
    OnPowerCommand,
    OnVehicleStateChanged,
    OnVehicleLeftLowPowerState,
    OnBatteryStateChanged,
    OnWakeup,
    OnHibernatePreparationFailed,
    OnLastDitchTriggered,
    OnLastDitchWakeup,
    OnLastDitchDisabled,
    OnLastDitchDefaultStateChanged,
    OnDefaultStateChanged,
    OnDisableModem,
    OnLowPowerAborted,
    OnProceedPastModemWait,
}

/// One declaration-ordered transition.
#[derive(Clone, Copy)]
pub struct Transition {
    pub from: StateId,
    pub event: EventId,
    pub to: StateId,
    pub guards: &'static [Guard],
    pub action: Action,
}

const HIGH: &[Guard] = &[IsPowerCommandHigherPriority, CanEnterLowPowerState];
const LASTDITCH: &[Guard] = &[
    IsLastDitchTriggered,
    IsLastDitchApplicableTarget,
    IsPowerCommandHigherPriority,
    CanEnterLowPowerState,
];

macro_rules! t {
    ($from:expr, $ev:expr, $to:expr, $g:expr, $a:expr) => {
        Transition {
            from: $from,
            event: $ev,
            to: $to,
            guards: $g,
            action: $a,
        }
    };
}

/// The declaration-ordered transition table: guards are tried in order and the
/// first transition whose guards all pass wins.
pub static TRANSITIONS: &[Transition] = &[
    // === from Running ===
    t!(
        S_RUNNING,
        EV_POWER_SUSPEND,
        S_SUSPEND_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_RUNNING,
        EV_POWER_SUSPEND,
        S_RUNNING,
        &[IsPowerCommandHigherPriority],
        Action::OnPowerCommand
    ),
    t!(
        S_RUNNING,
        EV_POWER_HIBERNATE,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_RUNNING,
        EV_POWER_HIBERNATE,
        S_RUNNING,
        &[IsPowerCommandHigherPriority],
        Action::OnPowerCommand
    ),
    t!(
        S_RUNNING,
        EV_POWER_HIBERNATE_FOR,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_RUNNING,
        EV_POWER_HIBERNATE_FOR,
        S_RUNNING,
        &[IsPowerCommandHigherPriority],
        Action::OnPowerCommand
    ),
    t!(
        S_RUNNING,
        EV_POWER_HIBERNATE_TIMER,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_RUNNING,
        EV_POWER_HIBERNATE_TIMER,
        S_RUNNING,
        &[IsPowerCommandHigherPriority],
        Action::OnPowerCommand
    ),
    t!(
        S_RUNNING,
        EV_POWER_REBOOT,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_RUNNING,
        EV_POWER_REBOOT,
        S_RUNNING,
        &[IsPowerCommandHigherPriority],
        Action::OnPowerCommand
    ),
    t!(
        S_RUNNING,
        EV_HIBERNATION_TIMER_EXPIRED,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_RUNNING,
        EV_HIBERNATION_TIMER_EXPIRED,
        S_RUNNING,
        &[IsPowerCommandHigherPriority],
        Action::OnPowerCommand
    ),
    t!(
        S_RUNNING,
        EV_POWER_RUN,
        S_RUNNING,
        &[],
        Action::OnPowerCommand
    ),
    t!(
        S_RUNNING,
        EV_HIBERNATE_PREPARATION_FAILED,
        S_RUNNING,
        &[],
        Action::OnHibernatePreparationFailed
    ),
    t!(
        S_RUNNING,
        EV_DEFAULT_STATE_CHANGED,
        S_RUNNING,
        &[],
        Action::OnDefaultStateChanged
    ),
    t!(
        S_RUNNING,
        EV_LAST_DITCH_CHECK,
        S_LOW_POWER_IMMINENT,
        LASTDITCH,
        Action::OnLastDitchTriggered
    ),
    t!(
        S_RUNNING,
        EV_VEHICLE_STATE_CHANGED,
        S_PRE_SUSPEND,
        &[CanEnterLowPowerState, IsTargetSuspend],
        Action::OnVehicleStateChanged
    ),
    t!(
        S_RUNNING,
        EV_VEHICLE_STATE_CHANGED,
        S_LOW_POWER_IMMINENT,
        &[CanEnterLowPowerState, IsTargetHibernate],
        Action::OnVehicleStateChanged
    ),
    t!(
        S_RUNNING,
        EV_VEHICLE_STATE_CHANGED,
        S_RUNNING,
        &[],
        Action::OnVehicleStateChanged
    ),
    t!(
        S_RUNNING,
        EV_BATTERY_BECAME_INACTIVE,
        S_PRE_SUSPEND,
        &[CanEnterLowPowerState, IsTargetSuspend],
        Action::OnBatteryStateChanged
    ),
    t!(
        S_RUNNING,
        EV_BATTERY_BECAME_INACTIVE,
        S_RUNNING,
        &[],
        Action::OnBatteryStateChanged
    ),
    t!(
        S_RUNNING,
        EV_EXPLICIT_HIBERNATE,
        S_RUNNING,
        &[IsPowerCommandHigherPriority, CanAcceptExplicitHibernate],
        Action::OnPowerCommand
    ),
    t!(
        S_RUNNING,
        EV_REEVALUATE,
        S_PRE_SUSPEND,
        &[CanEnterLowPowerState, IsTargetSuspend],
        Action::None
    ),
    t!(
        S_RUNNING,
        EV_REEVALUATE,
        S_LOW_POWER_IMMINENT,
        &[CanEnterLowPowerState, IsTargetHibernate],
        Action::None
    ),
    // === from PreSuspend ===
    t!(
        S_PRE_SUSPEND,
        EV_PRE_SUSPEND_TIMEOUT,
        S_SUSPEND_IMMINENT,
        &[CanEnterLowPowerState],
        Action::None
    ),
    t!(
        S_PRE_SUSPEND,
        EV_PRE_SUSPEND_TIMEOUT,
        S_RUNNING,
        &[],
        Action::None
    ),
    t!(
        S_PRE_SUSPEND,
        EV_POWER_RUN,
        S_RUNNING,
        &[],
        Action::OnPowerCommand
    ),
    t!(
        S_PRE_SUSPEND,
        EV_VEHICLE_STATE_CHANGED,
        S_RUNNING,
        &[IsVehicleNotInStandby],
        Action::OnVehicleLeftLowPowerState
    ),
    t!(
        S_PRE_SUSPEND,
        EV_BATTERY_BECAME_ACTIVE,
        S_RUNNING,
        &[],
        Action::OnBatteryStateChanged
    ),
    t!(
        S_PRE_SUSPEND,
        EV_POWER_HIBERNATE,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_PRE_SUSPEND,
        EV_POWER_HIBERNATE_FOR,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_PRE_SUSPEND,
        EV_POWER_HIBERNATE_TIMER,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_PRE_SUSPEND,
        EV_POWER_REBOOT,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_PRE_SUSPEND,
        EV_HIBERNATION_TIMER_EXPIRED,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_PRE_SUSPEND,
        EV_LAST_DITCH_CHECK,
        S_LOW_POWER_IMMINENT,
        LASTDITCH,
        Action::OnLastDitchTriggered
    ),
    t!(
        S_PRE_SUSPEND,
        EV_EXPLICIT_HIBERNATE,
        S_RUNNING,
        &[IsPowerCommandHigherPriority, CanAcceptExplicitHibernate],
        Action::OnPowerCommand
    ),
    // === from SuspendImminent ===
    t!(
        S_SUSPEND_IMMINENT,
        EV_SUSPEND_IMMINENT_TIMEOUT,
        S_WAITING_INHIBITORS,
        &[],
        Action::None
    ),
    t!(
        S_SUSPEND_IMMINENT,
        EV_POWER_RUN,
        S_RUNNING,
        &[],
        Action::OnPowerCommand
    ),
    t!(
        S_SUSPEND_IMMINENT,
        EV_VEHICLE_STATE_CHANGED,
        S_RUNNING,
        &[IsVehicleNotInStandby],
        Action::OnVehicleLeftLowPowerState
    ),
    t!(
        S_SUSPEND_IMMINENT,
        EV_BATTERY_BECAME_ACTIVE,
        S_RUNNING,
        &[],
        Action::OnBatteryStateChanged
    ),
    t!(
        S_SUSPEND_IMMINENT,
        EV_POWER_HIBERNATE,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_SUSPEND_IMMINENT,
        EV_POWER_HIBERNATE_FOR,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_SUSPEND_IMMINENT,
        EV_POWER_HIBERNATE_TIMER,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_SUSPEND_IMMINENT,
        EV_POWER_REBOOT,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_SUSPEND_IMMINENT,
        EV_HIBERNATION_TIMER_EXPIRED,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_SUSPEND_IMMINENT,
        EV_LAST_DITCH_CHECK,
        S_LOW_POWER_IMMINENT,
        LASTDITCH,
        Action::OnLastDitchTriggered
    ),
    t!(
        S_SUSPEND_IMMINENT,
        EV_EXPLICIT_HIBERNATE,
        S_RUNNING,
        &[IsPowerCommandHigherPriority, CanAcceptExplicitHibernate],
        Action::OnPowerCommand
    ),
    // === from LowPowerImminent ===
    t!(
        S_LOW_POWER_IMMINENT,
        EV_SUSPEND_IMMINENT_TIMEOUT,
        S_WAITING_INHIBITORS,
        &[],
        Action::None
    ),
    t!(
        S_LOW_POWER_IMMINENT,
        EV_DEFAULT_STATE_CHANGED,
        S_LOW_POWER_IMMINENT,
        &[IsAutomaticLastDitch],
        Action::OnLastDitchDefaultStateChanged
    ),
    t!(
        S_LOW_POWER_IMMINENT,
        EV_LAST_DITCH_DISABLED,
        S_RUNNING,
        &[IsAutomaticLastDitch],
        Action::OnLastDitchDisabled
    ),
    t!(
        S_LOW_POWER_IMMINENT,
        EV_POWER_RUN,
        S_RUNNING,
        &[],
        Action::OnPowerCommand
    ),
    t!(
        S_LOW_POWER_IMMINENT,
        EV_VEHICLE_STATE_CHANGED,
        S_RUNNING,
        &[IsVehicleNotInStandby],
        Action::OnVehicleLeftLowPowerState
    ),
    t!(
        S_LOW_POWER_IMMINENT,
        EV_POWER_HIBERNATE,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_LOW_POWER_IMMINENT,
        EV_POWER_HIBERNATE_FOR,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_LOW_POWER_IMMINENT,
        EV_EXPLICIT_HIBERNATE,
        S_RUNNING,
        &[IsPowerCommandHigherPriority, CanAcceptExplicitHibernate],
        Action::OnPowerCommand
    ),
    // === from WaitingInhibitors ===
    t!(
        S_WAITING_INHIBITORS,
        EV_INHIBITORS_CHANGED,
        S_ISSUING_LOW_POWER,
        &[HasNoBlockingInhibitors],
        Action::None
    ),
    t!(
        S_WAITING_INHIBITORS,
        EV_INHIBITORS_CHANGED,
        S_WAITING_INHIBITORS,
        &[HasOnlyModemInhibitors],
        Action::OnDisableModem
    ),
    t!(
        S_WAITING_INHIBITORS,
        EV_INHIBITOR_WAIT_TIMEOUT,
        S_ISSUING_LOW_POWER,
        &[CanProceedPastModemWait],
        Action::OnProceedPastModemWait
    ),
    t!(
        S_WAITING_INHIBITORS,
        EV_DEFAULT_STATE_CHANGED,
        S_WAITING_INHIBITORS,
        &[IsAutomaticLastDitch],
        Action::OnLastDitchDefaultStateChanged
    ),
    t!(
        S_WAITING_INHIBITORS,
        EV_LAST_DITCH_DISABLED,
        S_RUNNING,
        &[IsAutomaticLastDitch],
        Action::OnLastDitchDisabled
    ),
    t!(
        S_WAITING_INHIBITORS,
        EV_POWER_RUN,
        S_RUNNING,
        &[],
        Action::OnPowerCommand
    ),
    t!(
        S_WAITING_INHIBITORS,
        EV_VEHICLE_STATE_CHANGED,
        S_RUNNING,
        &[IsVehicleNotInStandby],
        Action::OnVehicleLeftLowPowerState
    ),
    t!(
        S_WAITING_INHIBITORS,
        EV_BATTERY_BECAME_ACTIVE,
        S_RUNNING,
        &[IsTargetSuspend],
        Action::OnBatteryStateChanged
    ),
    t!(
        S_WAITING_INHIBITORS,
        EV_POWER_HIBERNATE,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_WAITING_INHIBITORS,
        EV_POWER_HIBERNATE_FOR,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_WAITING_INHIBITORS,
        EV_POWER_HIBERNATE_TIMER,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_WAITING_INHIBITORS,
        EV_POWER_REBOOT,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_WAITING_INHIBITORS,
        EV_HIBERNATION_TIMER_EXPIRED,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_WAITING_INHIBITORS,
        EV_EXPLICIT_HIBERNATE,
        S_RUNNING,
        &[IsPowerCommandHigherPriority, CanAcceptExplicitHibernate],
        Action::OnPowerCommand
    ),
    // === from IssuingLowPower ===
    t!(
        S_ISSUING_LOW_POWER,
        EV_LATE_BLOCKING_INHIBITOR,
        S_WAITING_INHIBITORS,
        &[],
        Action::None
    ),
    t!(
        S_ISSUING_LOW_POWER,
        EV_LOW_POWER_ABORTED,
        S_RUNNING,
        &[],
        Action::OnLowPowerAborted
    ),
    t!(
        S_ISSUING_LOW_POWER,
        EV_POWER_HIBERNATE,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_ISSUING_LOW_POWER,
        EV_POWER_HIBERNATE,
        S_RUNNING,
        &[IsPowerCommandHigherPriority],
        Action::OnPowerCommand
    ),
    t!(
        S_ISSUING_LOW_POWER,
        EV_POWER_HIBERNATE_FOR,
        S_LOW_POWER_IMMINENT,
        HIGH,
        Action::OnPowerCommand
    ),
    t!(
        S_ISSUING_LOW_POWER,
        EV_POWER_HIBERNATE_FOR,
        S_RUNNING,
        &[IsPowerCommandHigherPriority],
        Action::OnPowerCommand
    ),
    t!(
        S_ISSUING_LOW_POWER,
        EV_DEFAULT_STATE_CHANGED,
        S_ISSUING_LOW_POWER,
        &[IsAutomaticLastDitch],
        Action::OnLastDitchDefaultStateChanged
    ),
    t!(
        S_ISSUING_LOW_POWER,
        EV_LAST_DITCH_DISABLED,
        S_RUNNING,
        &[IsAutomaticLastDitch],
        Action::OnLastDitchDisabled
    ),
    t!(
        S_ISSUING_LOW_POWER,
        EV_POWER_RUN,
        S_RUNNING,
        &[],
        Action::OnPowerCommand
    ),
    t!(
        S_ISSUING_LOW_POWER,
        EV_WAKEUP,
        S_LOW_POWER_IMMINENT,
        &[
            IsLastDitchTriggered,
            IsLastDitchApplicableTarget,
            CanEnterLowPowerState
        ],
        Action::OnLastDitchWakeup
    ),
    t!(
        S_ISSUING_LOW_POWER,
        EV_WAKEUP_RTC,
        S_LOW_POWER_IMMINENT,
        &[
            IsLastDitchTriggered,
            IsLastDitchApplicableTarget,
            CanEnterLowPowerState
        ],
        Action::OnLastDitchWakeup
    ),
    t!(
        S_ISSUING_LOW_POWER,
        EV_WAKEUP,
        S_PRE_SUSPEND,
        &[CanEnterLowPowerState, IsTargetSuspend],
        Action::OnWakeup
    ),
    t!(
        S_ISSUING_LOW_POWER,
        EV_WAKEUP,
        S_LOW_POWER_IMMINENT,
        &[CanEnterLowPowerState, IsTargetHibernate],
        Action::OnWakeup
    ),
    t!(
        S_ISSUING_LOW_POWER,
        EV_WAKEUP,
        S_RUNNING,
        &[],
        Action::OnWakeup
    ),
    t!(
        S_ISSUING_LOW_POWER,
        EV_WAKEUP_RTC,
        S_SUSPEND_IMMINENT,
        &[CanEnterLowPowerState, IsTargetSuspend],
        Action::OnWakeup
    ),
    t!(
        S_ISSUING_LOW_POWER,
        EV_WAKEUP_RTC,
        S_LOW_POWER_IMMINENT,
        &[CanEnterLowPowerState, IsTargetHibernate],
        Action::OnWakeup
    ),
    t!(
        S_ISSUING_LOW_POWER,
        EV_WAKEUP_RTC,
        S_RUNNING,
        &[],
        Action::OnWakeup
    ),
];

/// Per-state timeout kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeoutKind {
    None,
    PreSuspend,
    SuspendImminent,
    InhibitorWait,
}

#[derive(Clone, Copy)]
pub struct StateDef {
    pub id: StateId,
    pub timeout_event: Option<EventId>,
    pub timeout_kind: TimeoutKind,
}

pub static STATES: &[StateDef] = &[
    StateDef {
        id: S_RUNNING,
        timeout_event: None,
        timeout_kind: TimeoutKind::None,
    },
    StateDef {
        id: S_PRE_SUSPEND,
        timeout_event: Some(EV_PRE_SUSPEND_TIMEOUT),
        timeout_kind: TimeoutKind::PreSuspend,
    },
    StateDef {
        id: S_SUSPEND_IMMINENT,
        timeout_event: Some(EV_SUSPEND_IMMINENT_TIMEOUT),
        timeout_kind: TimeoutKind::SuspendImminent,
    },
    StateDef {
        id: S_LOW_POWER_IMMINENT,
        timeout_event: Some(EV_SUSPEND_IMMINENT_TIMEOUT),
        timeout_kind: TimeoutKind::SuspendImminent,
    },
    StateDef {
        id: S_WAITING_INHIBITORS,
        timeout_event: Some(EV_INHIBITOR_WAIT_TIMEOUT),
        timeout_kind: TimeoutKind::InhibitorWait,
    },
    StateDef {
        id: S_ISSUING_LOW_POWER,
        timeout_event: None,
        timeout_kind: TimeoutKind::None,
    },
];

pub fn state_def(id: StateId) -> &'static StateDef {
    STATES.iter().find(|s| s.id == id).expect("state declared")
}

/// State entry hooks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Enter {
    None,
    LowPowerImminent,
    WaitingInhibitors,
    IssuingLowPower,
}

pub fn on_enter(id: StateId) -> Enter {
    match id {
        S_LOW_POWER_IMMINENT => Enter::LowPowerImminent,
        S_WAITING_INHIBITORS => Enter::WaitingInhibitors,
        S_ISSUING_LOW_POWER => Enter::IssuingLowPower,
        _ => Enter::None,
    }
}

/// State exit hooks.
pub fn on_exit(id: StateId) -> bool {
    id == S_ISSUING_LOW_POWER
}

/// Map a target or transitional power state to the published
/// `power-manager:state` label.
pub fn map_power_state(state: &str) -> String {
    match state {
        "run" => "running",
        "suspend" => "suspending",
        "hibernate" => "hibernating",
        "hibernate-manual" => "hibernating-manual",
        "hibernate-timer" => "hibernating-timer",
        "hibernate-for" => "hibernating-for",
        "reboot" => "reboot",
        "suspend-imminent" => "suspending-imminent",
        "hibernate-imminent" => "hibernating-imminent",
        "hibernate-manual-imminent" => "hibernating-manual-imminent",
        "hibernate-timer-imminent" => "hibernating-timer-imminent",
        "hibernate-for-imminent" => "hibernating-for-imminent",
        "reboot-imminent" => "reboot-imminent",
        other => other,
    }
    .to_string()
}
