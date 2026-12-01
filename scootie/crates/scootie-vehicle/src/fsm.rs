//! Hierarchical vehicle state machine.
//!
//! `parked`, `hop-on` and `hop-on-learning` are children of an `at-rest`
//! parent that owns the auto-standby timer, and `hibernation-*` leaves share a
//! `hibernation` parent:
//!
//! * `child_rules` / parent rules evaluate child-specific rules first, then
//!   ancestor rules, so a child override (e.g. Parked's
//!   `unlock → ready-to-drive`) wins over the parent's.
//! * `blocked` drops blocked inputs on the hop-on states before any rule
//!   lookup, parent rules included.
//! * `at-rest` entry/exit (arm/cancel the auto-standby timer) fire only when a
//!   transition crosses the family boundary (LCA semantics).

use crate::consts::VehicleState;

/// FSM events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    // external commands
    Unlock,
    Lock,
    ForceLock,
    KeycardAuth,
    /// `complete-dbc` while in `stand-by` moves to `shutting-down` so the DBC
    /// gets a clean poweroff. This is the only FSM event the OTA lifecycle
    /// owns — `start-dbc` sets `vehicle.dbc-updating` and the watchdog without
    /// changing the FSM state.
    DbcUpdateComplete,
    // physical input / bus-observed
    DashboardReady,
    DashboardNotReady,
    KickstandDown,
    KickstandUp,
    BrakesPressed,
    BrakesReleased,
    SeatboxButton,
    SeatboxClosed,
    // hop-on family
    HopOnEngage,
    HopOnLearningEngage,
    HopOnRelease,
    // hibernation family
    /// `EvLockHibernate` — a `prepare-hibernate:<id>` from pm-service. The id
    /// rides as the dispatch payload, not in this enum (the guard compares it
    /// against `power-manager.hibernate-request-id`).
    LockHibernate,
    // timers
    ShutdownTimeout,
    AutoStandbyTimeout,
    WaitingSeatboxTimeout,
    HibernationInitialTimeout,
    HibernationConfirmTimeout,
    HibernationForceTimeout,
    HibernationFinalTimeout,
}

impl Event {
    pub fn wire(self) -> &'static str {
        match self {
            Event::Unlock => "unlock",
            Event::Lock => "lock",
            Event::ForceLock => "force-lock",
            Event::KeycardAuth => "keycard-auth",
            Event::DbcUpdateComplete => "dbc-update-complete",
            Event::DashboardReady => "dashboard-ready",
            Event::DashboardNotReady => "dashboard-not-ready",
            Event::KickstandDown => "kickstand-down",
            Event::KickstandUp => "kickstand-up",
            Event::BrakesPressed => "brakes-pressed",
            Event::BrakesReleased => "brakes-released",
            Event::SeatboxButton => "seatbox-button",
            Event::SeatboxClosed => "seatbox-closed",
            Event::HopOnEngage => "hop-on-engage",
            Event::HopOnLearningEngage => "hop-on-learning-engage",
            Event::HopOnRelease => "hop-on-release",
            Event::LockHibernate => "lock-hibernate",
            Event::ShutdownTimeout => "shutdown-timeout",
            Event::AutoStandbyTimeout => "auto-standby-timeout",
            Event::WaitingSeatboxTimeout => "waiting-seatbox-timeout",
            Event::HibernationInitialTimeout => "hibernation-initial-timeout",
            Event::HibernationConfirmTimeout => "hibernation-confirm-timeout",
            Event::HibernationForceTimeout => "hibernation-force-timeout",
            Event::HibernationFinalTimeout => "hibernation-final-timeout",
        }
    }
}

/// A guard over the current physical/latched state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Guard {
    KickstandUp,
    KickstandDown,
    SeatboxClosed,
    BrakesBoth,
    DashboardReady,
    HandlebarUnlocked,
    /// `CanEnterReadyToDrive`: kickstand up AND dashboard ready AND unlocked.
    CanEnterReadyToDrive,
    /// `CanAbortShutdown`: false once the DBC has been told to halt.
    CanAbortShutdown,
    /// `IsBrakeHibernationEnabled`: the `scooter.brake-hibernation` setting.
    BrakeHibernationEnabled,
    /// `IsHibernatePreparationCurrent`: the `prepare-hibernate:<id>` payload
    /// still matches `power-manager.hibernate-request-id`.
    HibernatePreparationCurrent,
}

/// A transition action (`fsm/actions.go`), run before the target state's entry
/// action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// `OnUnlock` — open the seatbox when the advanced setting is on.
    OnUnlock,
    /// `OnForceLock` — graceful shutdown, no handlebar lock.
    OnForceLock,
    /// `OnSeatboxButton` — open the seatbox.
    OnSeatboxButton,
    /// `OnLockHibernate` — arm the PM-originated preparation (no physical
    /// confirm at standby; pm-service owns the poweroff).
    OnLockHibernate,
    /// `OnHibernationComplete` — arm the physical confirm: at standby the
    /// vehicle submits its one `hibernate-manual` request.
    OnHibernationComplete,
}

/// One candidate rule: `event` moves to `to` when every guard holds.
#[derive(Clone, Copy)]
pub struct Rule {
    pub event: Event,
    pub to: VehicleState,
    pub guards: &'static [Guard],
    pub action: Option<Action>,
}

const fn r(event: Event, to: VehicleState) -> Rule {
    Rule {
        event,
        to,
        guards: &[],
        action: None,
    }
}
const fn rg(event: Event, to: VehicleState, guards: &'static [Guard]) -> Rule {
    Rule {
        event,
        to,
        guards,
        action: None,
    }
}
const fn ra(event: Event, to: VehicleState, action: Action) -> Rule {
    Rule {
        event,
        to,
        guards: &[],
        action: Some(action),
    }
}
const fn rga(event: Event, to: VehicleState, guards: &'static [Guard], action: Action) -> Rule {
    Rule {
        event,
        to,
        guards,
        action: Some(action),
    }
}

// ------------------------------------------------------------- rule tables

static STANDBY_RULES: &[Rule] = &[
    ra(Event::Unlock, VehicleState::Parked, Action::OnUnlock),
    ra(Event::KeycardAuth, VehicleState::Parked, Action::OnUnlock),
    r(Event::DbcUpdateComplete, VehicleState::ShuttingDown),
];

static PARKED_RULES: &[Rule] = &[
    rga(
        Event::Unlock,
        VehicleState::ReadyToDrive,
        &[Guard::CanEnterReadyToDrive],
        Action::OnUnlock,
    ),
    rg(
        Event::KickstandUp,
        VehicleState::ReadyToDrive,
        &[Guard::DashboardReady, Guard::HandlebarUnlocked],
    ),
    rg(
        Event::DashboardReady,
        VehicleState::ReadyToDrive,
        &[Guard::KickstandUp, Guard::HandlebarUnlocked],
    ),
    rg(
        Event::SeatboxButton,
        VehicleState::ReadyToDrive,
        &[Guard::KickstandUp, Guard::BrakesBoth],
    ),
    rga(
        Event::SeatboxButton,
        VehicleState::Parked,
        &[Guard::KickstandDown],
        Action::OnSeatboxButton,
    ),
    // Hibernation entry: both brakes held in parked, and the setting allows it.
    // The setting is a guard here rather than a sender-side suppression so a
    // mid-hold disable still lets `brakes-released` cancel.
    rg(
        Event::BrakesPressed,
        VehicleState::HibernationInitialHold,
        &[Guard::BrakeHibernationEnabled, Guard::BrakesBoth],
    ),
    // PM-originated preparation: `prepare-hibernate:<id>` while parked.
    rga(
        Event::LockHibernate,
        VehicleState::ShuttingDown,
        &[Guard::HibernatePreparationCurrent],
        Action::OnLockHibernate,
    ),
    r(Event::HopOnEngage, VehicleState::HopOn),
    r(Event::HopOnLearningEngage, VehicleState::HopOnLearning),
];

static READY_TO_DRIVE_RULES: &[Rule] = &[
    r(Event::KickstandDown, VehicleState::Parked),
    r(Event::DashboardNotReady, VehicleState::Parked),
    ra(
        Event::ForceLock,
        VehicleState::ShuttingDown,
        Action::OnForceLock,
    ),
];

static WAITING_SEATBOX_RULES: &[Rule] = &[
    r(Event::WaitingSeatboxTimeout, VehicleState::ShuttingDown),
    r(Event::SeatboxClosed, VehicleState::ShuttingDown),
    r(Event::KeycardAuth, VehicleState::ShuttingDown),
    r(Event::Lock, VehicleState::ShuttingDown),
    ra(Event::Unlock, VehicleState::Parked, Action::OnUnlock),
    ra(
        Event::ForceLock,
        VehicleState::ShuttingDown,
        Action::OnForceLock,
    ),
];

static SHUTTING_DOWN_RULES: &[Rule] = &[
    r(Event::ShutdownTimeout, VehicleState::Standby),
    rga(
        Event::Unlock,
        VehicleState::Parked,
        &[Guard::CanAbortShutdown],
        Action::OnUnlock,
    ),
];

static HOP_ON_RULES: &[Rule] = &[
    ra(Event::HopOnRelease, VehicleState::Parked, Action::OnUnlock),
    ra(Event::Unlock, VehicleState::Parked, Action::OnUnlock),
    ra(Event::KeycardAuth, VehicleState::Parked, Action::OnUnlock),
];

static HOP_ON_LEARNING_RULES: &[Rule] = &[
    ra(Event::HopOnRelease, VehicleState::Parked, Action::OnUnlock),
    ra(Event::Unlock, VehicleState::Parked, Action::OnUnlock),
];

// --- hibernation family (`fsm/definition.go` "Hibernation flow") ------------

static HIBERNATION_INITIAL_HOLD_RULES: &[Rule] = &[
    // Manual ready-to-drive: seatbox button with the kickstand up and both
    // brakes held cancels the hold and enters RTD.
    rg(
        Event::SeatboxButton,
        VehicleState::ReadyToDrive,
        &[Guard::KickstandUp, Guard::BrakesBoth],
    ),
    r(
        Event::HibernationInitialTimeout,
        VehicleState::HibernationAwaitingConfirm,
    ),
    r(Event::BrakesReleased, VehicleState::Parked),
];

static HIBERNATION_AWAITING_CONFIRM_RULES: &[Rule] = &[
    rg(
        Event::KeycardAuth,
        VehicleState::HibernationConfirm,
        &[Guard::SeatboxClosed],
    ),
    r(Event::KeycardAuth, VehicleState::HibernationSeatbox),
    r(Event::SeatboxButton, VehicleState::Parked),
    // The force window: both levers still held at expiry advances; otherwise
    // the guard fails and nothing happens (the 30 s window runs on).
    rg(
        Event::HibernationForceTimeout,
        VehicleState::HibernationConfirm,
        &[Guard::BrakesBoth],
    ),
    r(Event::HibernationConfirmTimeout, VehicleState::Parked),
];

static HIBERNATION_SEATBOX_RULES: &[Rule] = &[
    r(Event::SeatboxClosed, VehicleState::HibernationConfirm),
    r(Event::SeatboxButton, VehicleState::Parked),
];

static HIBERNATION_CONFIRM_RULES: &[Rule] = &[
    rga(
        Event::HibernationFinalTimeout,
        VehicleState::ShuttingDown,
        &[],
        Action::OnHibernationComplete,
    ),
    r(Event::SeatboxButton, VehicleState::Parked),
];

/// The `hibernation` parent rules — shared by every substate, evaluated *after*
/// the child's own.
static HIBERNATION_RULES: &[Rule] = &[
    ra(Event::Unlock, VehicleState::Parked, Action::OnUnlock),
    // Raising the kickstand cancels; skip the parked hop when the rider is also
    // ready to drive, so the (already-raised) kickstand can still produce a
    // fresh edge later.
    rg(
        Event::KickstandUp,
        VehicleState::ReadyToDrive,
        &[Guard::DashboardReady, Guard::HandlebarUnlocked],
    ),
    r(Event::KickstandUp, VehicleState::Parked),
];

fn hibernation_rules() -> &'static [Rule] {
    HIBERNATION_RULES
}

/// Child-specific rules, in declaration order (the order matters: the first
/// match wins).
fn child_rules(state: VehicleState) -> &'static [Rule] {
    match state {
        VehicleState::Standby => STANDBY_RULES,
        VehicleState::Parked => PARKED_RULES,
        VehicleState::ReadyToDrive => READY_TO_DRIVE_RULES,
        VehicleState::WaitingSeatbox => WAITING_SEATBOX_RULES,
        VehicleState::ShuttingDown => SHUTTING_DOWN_RULES,
        VehicleState::HopOn => HOP_ON_RULES,
        VehicleState::HopOnLearning => HOP_ON_LEARNING_RULES,
        VehicleState::HibernationInitialHold => HIBERNATION_INITIAL_HOLD_RULES,
        VehicleState::HibernationAwaitingConfirm => HIBERNATION_AWAITING_CONFIRM_RULES,
        VehicleState::HibernationSeatbox => HIBERNATION_SEATBOX_RULES,
        VehicleState::HibernationConfirm => HIBERNATION_CONFIRM_RULES,
    }
}

/// The `at-rest` parent rules — apply uniformly to parked, hop-on and
/// hop-on-learning, evaluated *after* the child's own.
static AT_REST_RULES: &[Rule] = &[
    rg(
        Event::Lock,
        VehicleState::ShuttingDown,
        &[Guard::SeatboxClosed],
    ),
    r(Event::Lock, VehicleState::WaitingSeatbox),
    ra(
        Event::ForceLock,
        VehicleState::ShuttingDown,
        Action::OnForceLock,
    ),
    rg(
        Event::KeycardAuth,
        VehicleState::ShuttingDown,
        &[Guard::KickstandDown, Guard::SeatboxClosed],
    ),
    rg(
        Event::KeycardAuth,
        VehicleState::WaitingSeatbox,
        &[Guard::KickstandDown],
    ),
    r(Event::AutoStandbyTimeout, VehicleState::ShuttingDown),
];

fn at_rest_rules() -> &'static [Rule] {
    AT_REST_RULES
}

/// `WithBlockedEvents` on the hop-on states: these inputs never reach the FSM
/// while the scooter is in the locked family.
fn blocked(state: VehicleState, event: Event) -> bool {
    if !matches!(state, VehicleState::HopOn | VehicleState::HopOnLearning) {
        return false;
    }
    matches!(
        event,
        Event::KickstandUp
            | Event::KickstandDown
            | Event::BrakesPressed
            | Event::BrakesReleased
            | Event::SeatboxButton
            | Event::SeatboxClosed
            | Event::DashboardReady
            | Event::DashboardNotReady
    )
}

/// The physical/latched facts the guards read.
#[derive(Clone, Copy, Debug, Default)]
pub struct GuardCtx {
    pub kickstand_up: bool,
    /// Read separately: `IsKickstandUp` and `IsKickstandDown` fail in opposite
    /// directions on a sensor error, so one boolean cannot stand for both.
    pub kickstand_down: bool,
    pub seatbox_closed: bool,
    pub brakes_both: bool,
    pub dashboard_ready: bool,
    pub handlebar_unlocked: bool,
    pub can_abort_shutdown: bool,
    /// `scooter.brake-hibernation` (default enabled).
    pub brake_hibernation_enabled: bool,
    /// The `prepare-hibernate:<id>` payload matches the live
    /// `power-manager.hibernate-request-id`. Not a latched fact: it is computed
    /// per dispatch from the event payload, so it defaults to `false`.
    pub hibernate_prep_current: bool,
}

impl GuardCtx {
    fn holds(&self, g: Guard) -> bool {
        match g {
            Guard::KickstandUp => self.kickstand_up,
            Guard::KickstandDown => self.kickstand_down,
            Guard::SeatboxClosed => self.seatbox_closed,
            Guard::BrakesBoth => self.brakes_both,
            Guard::DashboardReady => self.dashboard_ready,
            Guard::HandlebarUnlocked => self.handlebar_unlocked,
            Guard::CanEnterReadyToDrive => {
                self.kickstand_up && self.dashboard_ready && self.handlebar_unlocked
            }
            Guard::CanAbortShutdown => self.can_abort_shutdown,
            Guard::BrakeHibernationEnabled => self.brake_hibernation_enabled,
            Guard::HibernatePreparationCurrent => self.hibernate_prep_current,
        }
    }
}

/// Find the rule an event fires from `state`, or `None` when it is dropped.
///
/// Lookup evaluates the current state's rules first, then its parent family's
/// rules (`at-rest` or `hibernation`).
pub fn lookup(state: VehicleState, event: Event, ctx: &GuardCtx) -> Option<Rule> {
    if blocked(state, event) {
        return None;
    }
    let mut tables: [&[Rule]; 2] = [child_rules(state), &[]];
    if state.in_at_rest_family() {
        tables[1] = at_rest_rules();
    } else if state.in_hibernation_family() {
        tables[1] = hibernation_rules();
    }
    for table in tables {
        for rule in table {
            if rule.event == event && rule.guards.iter().all(|g| ctx.holds(*g)) {
                return Some(*rule);
            }
        }
    }
    None
}

#[cfg(test)]
#[path = "../tests/unit/fsm.rs"]
mod tests;
