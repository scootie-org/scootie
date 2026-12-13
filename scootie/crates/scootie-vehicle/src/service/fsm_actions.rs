//! FSM dispatch, guard context, state entry/exit actions, auto-standby, and hibernation flow.

use scootie_bus::broker::{field_text, Val};
use scootie_bus::state_keys_capnp::StateKey;

use crate::bus::Bus;

use crate::consts::*;
use crate::device::VehicleHardware;
use crate::fsm::{self, Action, Event, GuardCtx};

use super::Service;

impl Service {
    pub(super) fn publish_state(&mut self, bus: &mut dyn Bus) {
        let wire = self.state.wire();
        self.record_journal_fmt(|| format!("bus:vehicle.state={wire}"));
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[("state".into(), Val::Text(wire.into()))],
        );
    }

    fn guard_ctx(&mut self, dev: &mut dyn VehicleHardware) -> GuardCtx {
        // Kickstand-up and kickstand-down fail in *opposite* directions on a
        // read error: both fail closed so a dead line can never grant drive.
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
            hardware_ready: dev.ready(),
            handlebar_unlocked: self.steering.unlocked,
            can_abort_shutdown: !self.dbc_ota.poweroff_sent,
            brake_hibernation_enabled: self.settings.brake_hibernation_enabled,
            // Filled in by `dispatch` from the event payload; `false` unless a
            // `prepare-hibernate:<id>` is being dispatched.
            hibernate_prep_current: false,
        }
    }

    /// Check whether a `prepare-hibernate` payload id still equals
    /// `power-manager.hibernate-request-id`, so a cancelled or replaced request
    /// cannot move the vehicle.
    fn hibernate_prep_current(&mut self, payload: Option<&str>, bus: &mut dyn Bus) -> bool {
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
    pub(super) fn dispatch(
        &mut self,
        ev: Event,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) -> bool {
        self.dispatch_payload(ev, None, bus, dev)
    }

    /// [`Service::dispatch`] with the `lock-hibernate` request id (the only
    /// event whose guard reads a payload).
    pub(super) fn dispatch_payload(
        &mut self,
        ev: Event,
        payload: Option<&str>,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) -> bool {
        let mut ctx = self.guard_ctx(dev);
        if ev == Event::LockHibernate {
            ctx.hibernate_prep_current = self.hibernate_prep_current(payload, bus);
        }
        let Some(rule) = fsm::lookup(self.state, ev, &ctx) else {
            let state_wire = self.state.wire();
            if ev == Event::KickstandUp && self.state == VehicleState::Parked {
                log::info!(
                    "kickstand-up in parked refused: hardware_ready={}, handlebar_unlocked={}",
                    ctx.hardware_ready,
                    ctx.handlebar_unlocked
                );
            } else {
                log::debug!("event {} in {state_wire}: no transition", ev.wire());
            }
            self.record_journal_fmt(|| format!("fsm:drop {} in {state_wire}", ev.wire()));
            return false;
        };
        let from = self.state;
        log::info!(
            "state {} -> {} on {}",
            from.wire(),
            rule.to.wire(),
            ev.wire()
        );
        self.record_journal_fmt(|| {
            format!("fsm:{} -> {} on {}", from.wire(), rule.to.wire(), ev.wire())
        });

        // Transition action, then parent exit, then target entry.
        match rule.action {
            Some(Action::OnUnlock) => self.on_unlock(bus, dev),
            Some(Action::OnForceLock) | Some(Action::OnSeatboxButton) => {
                if ev == Event::SeatboxButton {
                    self.open_seatbox(bus, dev);
                }
            }
            Some(Action::OnLockHibernate) => {
                self.record_journal("action:lock-hibernate (pm preparation)");
                self.hibernation.request = true;
                self.hibernation.physical_request = false;
            }
            Some(Action::OnHibernationComplete) => {
                self.record_journal("action:hibernation-complete (physical confirm)");
                self.hibernation.request = true;
                self.hibernation.physical_request = true;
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

    /// Force the machine into `target` with no event. Exits the current state
    /// up to the LCA and enters the target's ancestor chain so the `at-rest`
    /// parent's arm/cancel still fires when crossing the family boundary.
    pub(super) fn force_state(
        &mut self,
        target: VehicleState,
        bus: &mut dyn Bus,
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

    /// Post-transition hook shared by normal dispatch and boot restore's forced
    /// transition.
    fn after_state_change(
        &mut self,
        from: VehicleState,
        bus: &mut dyn Bus,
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
                self.record_journal("fsm:replay pending unlock");
                self.dispatch(Event::Unlock, bus, dev);
            }
        }

        // `scooter:governor ondemand` — the CPU governor request on leaving
        // stand-by.
        if from == VehicleState::Standby && self.state != VehicleState::Standby {
            self.record_journal("queue:scooter:governor=ondemand");
            let _ = bus.queue_send(Q_GOVERNOR, b"ondemand");
        }
    }

    fn enter_state(
        &mut self,
        from: VehicleState,
        ev: Option<Event>,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) {
        // Every hibernation timer is state-scoped: clear them all, then arm the
        // one(s) the target state owns.
        self.hibernation.initial_at = None;
        self.hibernation.confirm_at = None;
        self.hibernation.force_at = None;
        self.hibernation.final_at = None;

        match self.state {
            VehicleState::Standby => self.enter_standby(Some(from), bus, dev),
            VehicleState::Parked => self.enter_parked(from, bus, dev),
            VehicleState::ReadyToDrive => self.enter_ready_to_drive(from, bus, dev),
            VehicleState::WaitingSeatbox => {
                self.waiting_seatbox_at = Some(self.now + self.cfg.waiting_seatbox_timeout_ms);
            }
            VehicleState::ShuttingDown => self.enter_shutting_down(
                matches!(ev, Some(Event::ForceLock | Event::DbcUpdateComplete)),
                bus,
                dev,
            ),
            VehicleState::HopOn => self.enter_hop_on(bus, dev),
            // `hop-on-learning`: no entry action — the learning sibling shares
            // hop-on's state shape but plays no user-facing side-effect.
            VehicleState::HopOnLearning => {}
            VehicleState::HibernationInitialHold => {
                self.hibernation.initial_at = Some(self.now + T_HIBERNATION_INITIAL);
                self.record_journal_fmt(|| {
                    format!(
                        "fsm:hibernation-initial-hold (both brakes held, {}s silent wait)",
                        T_HIBERNATION_INITIAL / 1_000
                    )
                });
            }
            VehicleState::HibernationAwaitingConfirm => {
                self.hibernation.confirm_at = Some(self.now + T_HIBERNATION_CONFIRM);
                self.hibernation.force_at = Some(self.now + T_HIBERNATION_FORCE);
                self.record_journal("fsm:hibernation-awaiting-confirm");
            }
            VehicleState::HibernationSeatbox => {
                self.record_journal("fsm:hibernation-seatbox (please close the seatbox)");
            }
            VehicleState::HibernationConfirm => {
                self.hibernation.final_at = Some(self.now + T_HIBERNATION_FINAL);
                self.record_journal("fsm:hibernation-confirm (final confirmation)");
            }
        }
    }

    /// Exit actions for `hop-on`: drop any positioning window, play the reverse
    /// cue, and release the steering lock only when hop-on engaged it.
    fn exit_state(&mut self, from: VehicleState, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        if from != VehicleState::HopOn {
            return;
        }
        self.cancel_handlebar_lock();
        let owned = self.steering.hop_on_lock_owned;
        self.steering.hop_on_lock_owned = false;
        self.record_journal("fsm:exit hop-on");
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
            self.record_journal("hop-on: releasing the steering lock it engaged");
            // The owned release is independent of the cancellable retry loop:
            // one pulse, then a sensor-confirmed latch update.
            self.cancel_handlebar_unlock();
            self.steering.unlock_attempts = 1;
            self.pulse_handlebar_lock(bus, dev, false);
            self.steering.unlock_at =
                Some(self.now + self.cfg.handlebar_lock_pulse_ms + T_HANDLEBAR_UNLOCK_DELAY);
        }
    }

    fn enter_at_rest(&mut self, bus: &mut dyn Bus) {
        self.keyless_countdown_active = false;
        if self.settings.auto_standby_seconds == 0 {
            return;
        }
        self.arm_auto_standby(bus, u64::from(self.settings.auto_standby_seconds) * 1_000);
    }

    fn exit_at_rest(&mut self, bus: &mut dyn Bus) {
        self.keyless_countdown_active = false;
        self.cancel_auto_standby(bus);
    }

    pub(super) fn reset_auto_standby(&mut self, bus: &mut dyn Bus) {
        if self.keyless_countdown_active {
            self.record_journal("interaction during lock-on-disconnect countdown; cancelling");
            self.clear_keyless_countdown(bus);
            return;
        }
        if self.state == VehicleState::Parked && self.settings.auto_standby_seconds > 0 {
            self.arm_auto_standby(bus, u64::from(self.settings.auto_standby_seconds) * 1_000);
        }
    }

    /// Arm the auto-standby timer for `duration_ms` and publish the deadline as
    /// Unix seconds.
    pub(super) fn arm_auto_standby(&mut self, bus: &mut dyn Bus, duration_ms: u64) {
        if duration_ms == 0 || !self.settings.onboarding_completed {
            return;
        }
        let deadline = self.now + duration_ms;
        self.auto_standby_at = Some(deadline);
        self.record_journal_fmt(|| format!("timer:auto-standby={deadline}"));
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[(
                "auto-standby-deadline".into(),
                Val::Text((self.wall_ms().saturating_add(duration_ms) / 1_000).to_string()),
            )],
        );
    }

    /// Drop the auto-standby timer and clear the published deadline.
    pub(super) fn cancel_auto_standby(&mut self, bus: &mut dyn Bus) {
        self.auto_standby_at = None;
        self.record_journal("timer:auto-standby=cancelled");
        let _ = bus.state_push(
            StateKey::Vehicle,
            &[("auto-standby-deadline".into(), Val::Absent)],
        );
    }

    /// Cancel the lock-on-BLE-disconnect countdown and restore the idle
    /// auto-standby timer when still parked with it enabled.
    pub(super) fn clear_keyless_countdown(&mut self, bus: &mut dyn Bus) {
        self.keyless_countdown_active = false;
        self.cancel_auto_standby(bus);
        if self.state == VehicleState::Parked && self.settings.auto_standby_seconds > 0 {
            self.arm_auto_standby(bus, u64::from(self.settings.auto_standby_seconds) * 1_000);
        }
    }

    pub(super) fn enter_standby(
        &mut self,
        from: Option<VehicleState>,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) {
        self.cancel_handlebar_unlock();
        // Turn off any active blinkers.
        self.blinker_off(dev, bus);
        self.resync_handlebar_latch(bus, dev);

        let from_parked = from == Some(VehicleState::Parked);
        if from_parked {
            if self.settings.handlebar_unlocked_override {
                self.log_info("service-mode: skipping handlebar re-lock on standby");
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
        self.dbc_ota.poweroff_sent = false;
    }

    fn enter_parked(
        &mut self,
        from: VehicleState,
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) {
        self.safety.pending_engine_poweroff = false;
        // Brake before power, so the motor cannot turn while the controller
        // comes up. Without a confirmed brake the ECU is driven dark instead.
        if self.write_output_faulted(bus, dev, OUT_ENGINE_BRAKE, true) {
            self.record_journal("engine brake engaged");
            self.set_power(bus, dev, OUT_ENGINE_POWER, true);
        } else {
            self.set_power(bus, dev, OUT_ENGINE_POWER, false);
            let _ = bus.fault_raise(FAULT_GROUP, &FAULT_ECU_HELD_UNPOWERED.to_string());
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
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) {
        if !dev.ready() || self.read_opt(dev, IN_HANDLEBAR_LOCK_SENSOR) != Some(true) {
            self.log_refusal(
                "drive refused: mandatory hardware unavailable or steering not verified unlocked",
            );
            let _ = bus.fault_raise(FAULT_GROUP, &FAULT_STEERING_UNLOCK_FAILED.to_string());
            self.force_state(VehicleState::Parked, bus, dev);
            return;
        }
        let _ = bus.fault_clear(FAULT_GROUP, &FAULT_STEERING_UNLOCK_FAILED.to_string());
        self.safety.pending_engine_poweroff = false;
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
            self.record_journal("fsm:recover dashboard-power-failed");
            self.force_state(VehicleState::Parked, bus, dev);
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
        bus: &mut dyn Bus,
        dev: &mut dyn VehicleHardware,
    ) {
        // Reaching `shutting-down` is a deliberate, orderly shutdown: drop any
        // restore marker from this power session so it never outlives the
        // session that wrote it.
        self.clear_restore_attempt(bus);
        self.dbc_ota.poweroff_sent = false;
        self.pending_unlock = false;
        self.cancel_handlebar_unlock();
        // A normal lock keeps fresh ECU motion evidence available until the
        // bounded close/positioning sequence completes. Force-lock still cuts
        // propulsion immediately and never closes the steering.
        self.safety.pending_engine_poweroff = !forced && !self.settings.handlebar_unlocked_override;
        if !self.write_output_faulted(bus, dev, OUT_ENGINE_BRAKE, true) {
            self.safety.pending_engine_poweroff = false;
        }
        if self.safety.pending_engine_poweroff
            && self.read_opt(dev, IN_HANDLEBAR_LOCK_SENSOR) == Some(true)
            && !self.set_power(bus, dev, OUT_ENGINE_POWER, true)
        {
            self.safety.pending_engine_poweroff = false;
        }
        if !self.safety.pending_engine_poweroff {
            self.set_power(bus, dev, OUT_ENGINE_POWER, false);
        }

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
            self.log_info("handlebar:lock=skipped (force-lock)");
        } else if self.settings.handlebar_unlocked_override {
            self.log_info("service-mode: skipping handlebar lock during shutdown");
        } else if self.safety.pending_engine_poweroff {
            self.lock_handlebar(bus, dev);
        }

        self.shutdown_at = Some(self.now + self.cfg.shutdown_timeout_ms);

        // A hibernation request overrides a DBC-download hold, but never an
        // install-time block: an installer holding `install:dbc` keeps the DBC
        // powered until it releases the block.
        let mut updating = self.dbc_ota.updating;
        if self.dbc_ota.updating && self.hibernation.request {
            // Drop the hold only when `power:inhibits` is readable and free of
            // `install:dbc`; treat an unreadable set as blocked so we never cut
            // power mid-install.
            let install_blocked = match bus.set_all(SET_POWER_INHIBITS) {
                Ok(m) => holds_dbc_install(&m),
                Err(_) => true,
            };
            if !install_blocked {
                self.log_info("hibernate: dropping the DBC update hold (no install block)");
                self.dbc_ota.updating = false;
                updating = false;
                let _ = bus.set_remove(SET_POWER_INHIBITS, INHIBIT_DBC_UPDATE);
            }
        }

        // Ask the DBC to halt cleanly; the GPIO cut in enter_standby is the
        // hard backstop. Suppressed while a DBC update is still in flight, but
        // not for the post-update shutdown (`complete-dbc` clears the flag
        // before entering `shutting-down`).
        if updating {
            self.record_journal("queue:dbc:command=poweroff suppressed (DBC update in progress)");
        } else {
            self.record_journal("queue:dbc:command=poweroff");
            if bus.queue_send(Q_DBC_COMMAND, b"poweroff").is_ok() {
                self.dbc_ota.poweroff_sent = true;
            }
        }
    }

    fn enter_hop_on(&mut self, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        let (l, r) = self.brake_states(dev);
        self.cue(
            dev,
            if l || r {
                CUE_PARKED_TO_STANDBY_BRAKE_ON
            } else {
                CUE_PARKED_TO_STANDBY_BRAKE_OFF
            },
        );
        // Hop-on arms the same positioning window as a park→standby lock;
        // ownership is recorded only once the sensor confirms the engagement.
        self.lock_handlebar(bus, dev);
    }

    fn on_unlock(&mut self, bus: &mut dyn Bus, dev: &mut dyn VehicleHardware) {
        self.cancel_hibernation_request(bus);
        if !self.settings.open_seatbox_on_unlock {
            return;
        }
        self.record_journal("action:open-seatbox-on-unlock");
        self.open_seatbox(bus, dev);
    }

    /// Clear both hibernation request flags and, if a request was armed, notify
    /// `scootie-pm` that the intent is gone. Called on unlock and when an
    /// `unlock` arrives while the DBC is already halting.
    pub(super) fn cancel_hibernation_request(&mut self, bus: &mut dyn Bus) {
        let hibernating = self.hibernation.request;
        self.hibernation.request = false;
        self.hibernation.physical_request = false;
        if hibernating {
            self.record_journal("queue:scooter:power=hibernate-cancel");
            let _ = bus.queue_send(Q_POWER, b"hibernate-cancel");
        }
    }

    /// Fired once on the `shutting-down -> stand-by` edge. A **physical**
    /// brake-hold confirm submits its single `hibernate-manual` request here
    /// (after stand-by is published); a PM-originated preparation submits
    /// nothing, so it cannot overwrite `scootie-pm`'s own timed intent.
    fn complete_hibernation_shutdown(&mut self, bus: &mut dyn Bus) {
        let physical = self.hibernation.physical_request;
        self.hibernation.physical_request = false;
        self.hibernation.request = false;
        if physical {
            self.record_journal("queue:scooter:power=hibernate-manual");
            let _ = bus.queue_send(Q_POWER, b"hibernate-manual");
        }
    }
}
