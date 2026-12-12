use super::*;

fn ctx() -> GuardCtx {
    GuardCtx {
        kickstand_up: true,
        kickstand_down: false,
        seatbox_closed: true,
        brakes_both: false,
        dashboard_ready: true,
        handlebar_unlocked: true,
        can_abort_shutdown: true,
        brake_hibernation_enabled: true,
        hibernate_prep_current: false,
    }
}

#[test]
fn parked_unlock_needs_all_three_conditions() {
    assert_eq!(
        lookup(VehicleState::Parked, Event::Unlock, &ctx()).map(|r| r.to),
        Some(VehicleState::ReadyToDrive)
    );
    // …and there is no fallback: `parked` defines its own `unlock`, so the
    // at-rest parent's `unlock → parked` is not consulted.
    let mut c = ctx();
    c.dashboard_ready = false;
    assert!(lookup(VehicleState::Parked, Event::Unlock, &c).is_none());
}

#[test]
fn at_rest_lock_falls_back_to_waiting_seatbox_when_open() {
    let mut c = ctx();
    c.seatbox_closed = false;
    assert_eq!(
        lookup(VehicleState::Parked, Event::Lock, &c).map(|r| r.to),
        Some(VehicleState::WaitingSeatbox)
    );
    assert_eq!(
        lookup(VehicleState::Parked, Event::Lock, &ctx()).map(|r| r.to),
        Some(VehicleState::ShuttingDown)
    );
}

#[test]
fn hop_on_blocks_physical_inputs_but_not_commands() {
    let c = ctx();
    for ev in [
        Event::KickstandUp,
        Event::KickstandDown,
        Event::BrakesPressed,
        Event::BrakesReleased,
        Event::SeatboxButton,
        Event::SeatboxClosed,
        Event::DashboardReady,
        Event::DashboardNotReady,
    ] {
        assert!(
            lookup(VehicleState::HopOn, ev, &c).is_none(),
            "{ev:?} must be blocked"
        );
    }
    assert_eq!(
        lookup(VehicleState::HopOn, Event::HopOnRelease, &c).map(|r| r.to),
        Some(VehicleState::Parked)
    );
    // Hop-on inherits the at-rest escape paths.
    assert_eq!(
        lookup(VehicleState::HopOn, Event::AutoStandbyTimeout, &c).map(|r| r.to),
        Some(VehicleState::ShuttingDown)
    );
}

#[test]
fn hop_on_learning_keycard_inherits_the_at_rest_lock() {
    let c = ctx();
    // Kickstand down + seatbox closed in learning → lock, same as parked.
    let mut c2 = c;
    c2.kickstand_up = false;
    c2.kickstand_down = true;
    assert_eq!(
        lookup(VehicleState::HopOnLearning, Event::KeycardAuth, &c2).map(|r| r.to),
        Some(VehicleState::ShuttingDown)
    );
    // Hop-on overrides it to a release.
    assert_eq!(
        lookup(VehicleState::HopOn, Event::KeycardAuth, &c2).map(|r| r.to),
        Some(VehicleState::Parked)
    );
}

#[test]
fn force_lock_from_every_locked_state_is_graceful() {
    for s in [
        VehicleState::Parked,
        VehicleState::HopOn,
        VehicleState::HopOnLearning,
        VehicleState::ReadyToDrive,
        VehicleState::WaitingSeatbox,
    ] {
        let rule = lookup(s, Event::ForceLock, &ctx()).expect("force-lock must be accepted");
        assert_eq!(rule.to, VehicleState::ShuttingDown);
        assert_eq!(rule.action, Some(Action::OnForceLock));
    }
}

#[test]
fn hibernation_entry_needs_both_brakes_and_the_setting() {
    let mut c = ctx();
    c.brakes_both = true;
    assert_eq!(
        lookup(VehicleState::Parked, Event::BrakesPressed, &c).map(|r| r.to),
        Some(VehicleState::HibernationInitialHold)
    );
    // One lever alone: only the next press makes `brakes_both` true, and a
    // single-lever release never enters.
    c.brakes_both = false;
    assert!(lookup(VehicleState::Parked, Event::BrakesPressed, &c).is_none());
    // Setting off: entry is refused, but the event is not suppressed (the
    // release path stays reachable).
    c.brakes_both = true;
    c.brake_hibernation_enabled = false;
    assert!(lookup(VehicleState::Parked, Event::BrakesPressed, &c).is_none());
}

#[test]
fn initial_hold_advances_on_timeout_and_release_cancels() {
    assert_eq!(
        lookup(
            VehicleState::HibernationInitialHold,
            Event::HibernationInitialTimeout,
            &ctx()
        )
        .map(|r| r.to),
        Some(VehicleState::HibernationAwaitingConfirm)
    );
    assert_eq!(
        lookup(
            VehicleState::HibernationInitialHold,
            Event::BrakesReleased,
            &ctx()
        )
        .map(|r| r.to),
        Some(VehicleState::Parked)
    );
}

#[test]
fn awaiting_confirm_force_window_is_guarded_on_the_brakes() {
    let mut held = ctx();
    held.brakes_both = true;
    assert_eq!(
        lookup(
            VehicleState::HibernationAwaitingConfirm,
            Event::HibernationForceTimeout,
            &held
        )
        .map(|r| r.to),
        Some(VehicleState::HibernationConfirm)
    );
    // Levers released: the force timeout does nothing, the 30 s window runs
    // on until it cancels to parked.
    let released = ctx();
    assert!(lookup(
        VehicleState::HibernationAwaitingConfirm,
        Event::HibernationForceTimeout,
        &released
    )
    .is_none());
    assert_eq!(
        lookup(
            VehicleState::HibernationAwaitingConfirm,
            Event::HibernationConfirmTimeout,
            &released
        )
        .map(|r| r.to),
        Some(VehicleState::Parked)
    );
}

#[test]
fn hibernation_parent_cancels_from_every_substate() {
    for s in [
        VehicleState::HibernationInitialHold,
        VehicleState::HibernationAwaitingConfirm,
        VehicleState::HibernationSeatbox,
        VehicleState::HibernationConfirm,
    ] {
        let rule = lookup(s, Event::Unlock, &ctx()).expect("unlock cancels hibernation");
        assert_eq!(rule.to, VehicleState::Parked);
        assert_eq!(rule.action, Some(Action::OnUnlock));
        assert_eq!(
            lookup(s, Event::KickstandUp, &ctx()).map(|r| r.to),
            Some(VehicleState::ReadyToDrive),
            "kickstand up with a ready dashboard skips the parked hop from {s:?}"
        );
    }
}

#[test]
fn confirm_final_timeout_shuts_down_with_the_hibernate_action() {
    let rule = lookup(
        VehicleState::HibernationConfirm,
        Event::HibernationFinalTimeout,
        &ctx(),
    )
    .expect("the final timeout must fire");
    assert_eq!(rule.to, VehicleState::ShuttingDown);
    assert_eq!(rule.action, Some(Action::OnHibernationComplete));
}

#[test]
fn lock_hibernate_only_from_parked_and_only_for_a_current_request() {
    let mut c = ctx();
    c.hibernate_prep_current = true;
    let rule = lookup(VehicleState::Parked, Event::LockHibernate, &c)
        .expect("a current preparation must be accepted");
    assert_eq!(rule.to, VehicleState::ShuttingDown);
    assert_eq!(rule.action, Some(Action::OnLockHibernate));

    // A stale or replaced id fails the guard.
    c.hibernate_prep_current = false;
    assert!(lookup(VehicleState::Parked, Event::LockHibernate, &c).is_none());
    // No other state defines it.
    c.hibernate_prep_current = true;
    for s in [
        VehicleState::Standby,
        VehicleState::ReadyToDrive,
        VehicleState::WaitingSeatbox,
        VehicleState::HibernationConfirm,
    ] {
        assert!(
            lookup(s, Event::LockHibernate, &c).is_none(),
            "lock-hibernate must not fire from {s:?}"
        );
    }
}

#[test]
fn standby_dbc_update_complete_gives_the_dbc_a_clean_shutdown() {
    // `Standby + DbcUpdateComplete -> ShuttingDown`: the only OTA-driven FSM
    // transition, giving the DBC a clean shutdown when an update completes in
    // stand-by.
    assert_eq!(
        lookup(VehicleState::Standby, Event::DbcUpdateComplete, &ctx()).map(|r| r.to),
        Some(VehicleState::ShuttingDown)
    );
    // No other state defines it: the update lifecycle is flag-driven, not a
    // separate FSM state.
    for s in [
        VehicleState::Parked,
        VehicleState::ReadyToDrive,
        VehicleState::WaitingSeatbox,
        VehicleState::ShuttingDown,
        VehicleState::HopOn,
        VehicleState::HopOnLearning,
        VehicleState::HibernationInitialHold,
        VehicleState::HibernationAwaitingConfirm,
        VehicleState::HibernationSeatbox,
        VehicleState::HibernationConfirm,
    ] {
        assert!(
            lookup(s, Event::DbcUpdateComplete, &ctx()).is_none(),
            "dbc-update-complete must not fire from {s:?}"
        );
    }
}
