//! FSM transition actions: power commands, vehicle/battery transitions,
//! wakeup handling, low-power aborts, and automatic last-ditch lifecycle.

use scootie_bus::state_keys_capnp::StateKey;

use crate::bus::*;
use crate::fsm::*;

use super::{Service, PREP_REJECTED_REASON};

/// Base retry backoff after a transient low-power abort (`-EBUSY`, quiesce
/// timeout, wake profile failure) so autosuspend retries while parked without
/// hot-looping `/sys/power/state`.
const ABORT_RETRY_BASE_MS: u64 = 10_000;
const ABORT_RETRY_MAX_MS: u64 = 300_000;

/// The reason published for a failed preparation: the payload carries the
/// producer's string verbatim, and the 70 s timeout and the vehicle rejection
/// are distinct strings. An empty payload falls back to the default rejection
/// reason rather than publishing nothing.
pub(super) fn prep_failure_reason(error: &str) -> &str {
    if error.is_empty() {
        PREP_REJECTED_REASON
    } else {
        error
    }
}

impl Service {
    pub(super) fn action(&mut self, action: Action, ev: &Event, bus: &mut dyn Bus) {
        match action {
            Action::None => {}
            Action::OnPowerCommand => self.on_power_command_action(ev, bus),
            Action::OnVehicleStateChanged => self.on_vehicle_state_action(ev, bus),
            Action::OnVehicleLeftLowPowerState => self.on_vehicle_left_low_power(ev, bus),
            Action::OnBatteryStateChanged => self.on_battery_state(ev),
            Action::OnWakeup => self.on_wakeup(ev, bus),
            Action::OnHibernatePreparationFailed => self.on_hibernate_prep_failed(ev, bus),
            Action::OnLastDitchTriggered => self.begin_automatic_last_ditch(),
            Action::OnLastDitchWakeup => {
                self.on_wakeup(ev, bus);
                self.begin_automatic_last_ditch();
            }
            Action::OnLastDitchDisabled => self.on_last_ditch_disabled(bus),
            Action::OnLastDitchDefaultStateChanged => {
                if let Payload::Power { target, .. } = &ev.payload {
                    self.battery_guard.last_ditch_fallback = target.clone();
                }
            }
            Action::OnDefaultStateChanged => {
                if let Payload::Power { target, .. } = &ev.payload {
                    self.transition.target = target.clone();
                    self.clear_automatic_last_ditch();
                    self.wake_timer.hibernate_for_wake_seconds = 0;
                    self.wake_timer.armed = false;
                }
            }
            Action::OnDisableModem => self.disable_modem(bus),
            Action::OnLowPowerAborted => self.on_low_power_aborted(bus),
            Action::OnProceedPastModemWait => {
                self.transition.modem_wait_timed_out = true;
                self.log_warn(
                    "modem inhibitor wait timed out; proceeding without waiting for modem",
                );
            }
        }
    }

    fn on_power_command_action(&mut self, ev: &Event, bus: &mut dyn Bus) {
        let Payload::Power {
            target,
            explicit,
            wake_seconds,
        } = &ev.payload
        else {
            return;
        };
        self.transition.abort_retry_at = None;
        self.transition.abort_retry_count = 0;
        if *explicit {
            let state = match self.explicit_hibernate_state(target, bus) {
                Ok(s) => s,
                Err(_) => {
                    // `CanAcceptExplicitHibernate` already published `rejected`
                    // and blocked the transition, so this arm is normally
                    // unreachable; if it is reached it must not publish a
                    // second, contradictory status.
                    self.clear_hibernate_request("cancelled", "request replaced", bus);
                    self.transition.target = T_RUN.to_string();
                    return;
                }
            };
            self.clear_hibernate_request("cancelled", "request replaced", bus);
            self.transition.target = target.clone();
            self.clear_automatic_last_ditch();
            self.wake_timer.hibernate_for_wake_seconds = if target == T_HIBERNATE_FOR {
                *wake_seconds
            } else {
                0
            };
            self.wake_timer.armed = false;
            self.transition.vehicle = state.clone();
            self.prepare_explicit_hibernate(&state, bus);
            if state == VEHICLE_STANDBY {
                self.enqueue(Event::vehicle(state));
            }
            return;
        }
        self.clear_hibernate_request("cancelled", "request replaced", bus);
        self.transition.target = target.clone();
        self.clear_automatic_last_ditch();
        if target == T_RUN {
            self.enable_modem(bus);
        }
        self.wake_timer.hibernate_for_wake_seconds = if target == T_HIBERNATE_FOR {
            *wake_seconds
        } else {
            0
        };
        self.wake_timer.armed = false;
    }

    fn on_vehicle_state_action(&mut self, ev: &Event, bus: &mut dyn Bus) {
        let Payload::Vehicle(state) = &ev.payload else {
            return;
        };
        let old = self.transition.vehicle.clone();
        let new = state.clone();
        self.transition.vehicle = new.clone();
        self.transition.vehicle_standby = new == VEHICLE_STANDBY;
        if old != new {
            self.transition.abort_retry_at = None;
            self.transition.abort_retry_count = 0;
        }

        if new == VEHICLE_STANDBY {
            // The vehicle accepted the preparation; stop the 70 s timeout.
            self.transition.prep_deadline_ms = None;
            if !self.transition.hibernate_request_id.is_empty() {
                self.publish(
                    bus,
                    StateKey::PowerManager,
                    &[
                        (F_HIBERNATE_STATUS, "preparing-power"),
                        (F_HIBERNATE_ERROR, ""),
                    ],
                );
            }
        } else if !self.transition.hibernate_request_id.is_empty()
            && (new == VEHICLE_READY
                || old == VEHICLE_STANDBY
                || (old == VEHICLE_SHUTTING_DOWN && new != VEHICLE_SHUTTING_DOWN))
        {
            self.clear_hibernate_request("cancelled", "vehicle shutdown interrupted", bus);
            self.transition.target = T_RUN.to_string();
        }
        let is_active = new == VEHICLE_READY;
        let was_active = old == VEHICLE_READY;
        if was_active && !is_active {
            self.timer.reset(true, self.now_ms);
        } else if is_active && !was_active {
            self.timer.reset(false, self.now_ms);
        }
        if (old == VEHICLE_STANDBY && new != VEHICLE_STANDBY) || new == VEHICLE_READY {
            self.transition.target = self.cfg.default_state.clone();
            self.clear_automatic_last_ditch();
            self.enable_modem(bus);
        }
    }

    fn on_vehicle_left_low_power(&mut self, ev: &Event, bus: &mut dyn Bus) {
        self.clear_hibernate_request("cancelled", "vehicle left stand-by", bus);
        if let Payload::Vehicle(state) = &ev.payload {
            let old = self.transition.vehicle.clone();
            self.transition.vehicle = state.clone();
            self.transition.vehicle_standby = state == VEHICLE_STANDBY;
            let is_active = state == VEHICLE_READY;
            let was_active = old == VEHICLE_READY;
            if was_active && !is_active {
                self.timer.reset(true, self.now_ms);
            } else if is_active && !was_active {
                self.timer.reset(false, self.now_ms);
            }
        }
        self.transition.target = self.cfg.default_state.clone();
        self.clear_automatic_last_ditch();
        self.enable_modem(bus);
        self.transition.abort_retry_at = None;
        self.transition.abort_retry_count = 0;
    }

    fn on_battery_state(&mut self, ev: &Event) {
        if let Payload::Battery { slot, state } = &ev.payload {
            match slot.as_str() {
                "0" => self.transition.battery0 = state.clone(),
                "1" => self.transition.battery1 = state.clone(),
                _ => {}
            }
        }
    }

    fn on_wakeup(&mut self, ev: &Event, bus: &mut dyn Bus) {
        self.transition.abort_retry_at = None;
        self.transition.abort_retry_count = 0;
        self.transition.wakeup_seq = self.transition.wakeup_seq.saturating_add(1);
        let seq = self.transition.wakeup_seq.to_string();
        let reason = match &ev.payload {
            Payload::Wakeup { reason } => reason.clone(),
            _ => String::new(),
        };
        self.publish(
            bus,
            StateKey::PowerManager,
            &[(F_WAKEUP_SOURCE, &reason), (F_WAKEUP_SEQ, &seq)],
        );
        self.set_state("running", true, bus);
    }

    fn on_low_power_aborted(&mut self, bus: &mut dyn Bus) {
        self.quiesce.clear();
        self.wake_timer.awaiting = false;
        self.transition.modem_wait_timed_out = false;
        self.clear_hibernate_request("cancelled", "low power aborted", bus);
        self.transition.target = self.cfg.default_state.clone();
        self.clear_automatic_last_ditch();
        self.enable_modem(bus);
        if self.cfg.default_state != T_RUN {
            let shift = self.transition.abort_retry_count.min(5);
            let delay = ABORT_RETRY_BASE_MS
                .saturating_mul(1u64 << shift)
                .min(ABORT_RETRY_MAX_MS);
            self.transition.abort_retry_count = self.transition.abort_retry_count.saturating_add(1);
            self.transition.abort_retry_at = Some(self.now_ms + delay);
        } else {
            self.transition.abort_retry_at = None;
            self.transition.abort_retry_count = 0;
        }
    }

    fn on_hibernate_prep_failed(&mut self, ev: &Event, bus: &mut dyn Bus) {
        if let Payload::HibernatePrep { request_id, error } = &ev.payload {
            if request_id.is_empty() || *request_id != self.transition.hibernate_request_id {
                return;
            }
            // The producer's error is published verbatim (the timeout and the
            // vehicle rejection are different strings); only an empty one falls
            // back to the default rejection reason.
            let reason = prep_failure_reason(error);
            self.clear_hibernate_request("failed", reason, bus);
            self.transition.target = T_RUN.to_string();
        }
    }

    fn begin_automatic_last_ditch(&mut self) {
        if !self.battery_guard.automatic_last_ditch {
            self.battery_guard.last_ditch_fallback = self.transition.target.clone();
        }
        self.battery_guard.automatic_last_ditch = true;
        self.transition.target = T_HIBERNATE.to_string();
        self.wake_timer.hibernate_for_wake_seconds = 0;
        self.wake_timer.armed = false;
    }

    fn clear_automatic_last_ditch(&mut self) {
        self.battery_guard.automatic_last_ditch = false;
        self.battery_guard.last_ditch_fallback.clear();
    }

    fn on_last_ditch_disabled(&mut self, bus: &mut dyn Bus) {
        let fallback = if self.battery_guard.last_ditch_fallback.is_empty() {
            self.cfg.default_state.clone()
        } else {
            self.battery_guard.last_ditch_fallback.clone()
        };
        self.transition.target = fallback.clone();
        self.wake_timer.hibernate_for_wake_seconds = 0;
        self.wake_timer.armed = false;
        self.clear_automatic_last_ditch();
        if fallback == T_RUN {
            self.enable_modem(bus);
        }
        let v = self.live_vehicle(bus);
        self.enqueue(Event::vehicle(v));
    }
}
