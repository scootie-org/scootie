//! Reader policy predicates and external input handlers (vehicle state,
//! seatbox lock, and slot role).

use super::fsm::{next_latched_seatbox_closed, Ev, St};
use super::{Env, Reader, Tk, VehicleState};
use crate::config::Role;
use crate::consts::*;
use crate::data::is_battery_empty;

impl Reader {
    pub(super) fn check_state_correct(&self) -> bool {
        if self.admission.lock().waiting(self.index, self.data.state) {
            return true;
        }
        if self.enabled && !is_battery_empty(&self.data) {
            return self.data.state == BmsState::Active;
        }
        self.data.state == BmsState::Idle || self.data.state == BmsState::Asleep
    }

    /// Check whether the pack matches the commanded state and update fault 32:
    /// raise fault 32 only when the pack is not in the expected state *and*
    /// the service is not deliberately switching on a low-SOC/faulted pack
    /// *and* the frame actually carried data.
    pub(super) fn check_state_correct_with_fault(&mut self, env: &mut Env) -> bool {
        let correct = self.check_state_correct();
        let trying_to_switch_on_with_low_soc_or_fault =
            self.enabled && (self.data.low_soc || self.data.fault_code != 0);
        let criteria = !correct
            && !trying_to_switch_on_with_low_soc_or_fault
            && self.data.empty_or_0_data == 0;
        // Edge-triggered on the *criteria*: this condition node is re-entered
        // on every command cycle, and a repeated same request would restart
        // the 5 s debounce forever.
        if self.last_cond_state_fault != Some(criteria) {
            self.last_cond_state_fault = Some(criteria);
            self.set_fault(FAULT_BMS_NOT_FOLLOWING_CMD, criteria, env);
        }
        correct
    }

    /// Pure predicate with no fault side effect: an inactive pack is anything
    /// other than `Active`, so an unrecognised state word counts as inactive.
    pub(super) fn check_inactive(&self) -> bool {
        self.data.state != BmsState::Active
    }

    pub(super) fn should_send_on(&self) -> bool {
        self.enabled && !is_battery_empty(&self.data)
    }

    pub(super) fn should_keep_active(&self, env: &Env) -> bool {
        self.role == Role::Active && env.live.effective_keep_active()
    }

    pub(super) fn get_heartbeat_interval(&self, env: &Env) -> u64 {
        match self.role {
            Role::Inactive => env.cfg.off_update_time_ms,
            // Outside stand-by an enabled pack gets the fast keep-alive (10 s)
            // because the BMS falls asleep otherwise; stand-by uses the
            // configured beat, and an inactive slot uses the slow off-update.
            // An unknown vehicle state is not stand-by, so it keeps the fast beat.
            Role::Active if self.vehicle_state == VehicleState::Standby => {
                env.cfg.heartbeat_timeout_ms
            }
            Role::Active => env.cfg.update_on_ms,
        }
    }

    pub(super) fn get_remaining_cmd_time(&self) -> u64 {
        let elapsed = self.now.saturating_sub(self.last_cmd_time_ms);
        T_CMD.saturating_sub(elapsed)
    }

    pub(super) fn get_opened_time(&self) -> u64 {
        if self.just_inserted {
            T_CMD
        } else if self.just_opened {
            if self.data.state == BmsState::Asleep {
                T_CMD_FIRST_OPENED_ASLEEP
            } else {
                T_CMD_FIRST_OPENED_AWAKE
            }
        } else {
            T_CMD_SLOW
        }
    }

    pub(super) fn get_inserted_time(&self) -> u64 {
        if self.just_inserted {
            T_CMD
        } else {
            T_CMD_SLOW
        }
    }

    pub(super) fn zero_retry_counters(&mut self) {
        self.data.empty_or_0_data = 0;
    }

    pub(super) fn stop_timer_if_battery_empty(&mut self, env: &mut Env) {
        if is_battery_empty(&self.data) {
            self.clear_timer(Tk::Heartbeat);
            self.data.state = BmsState::Idle;
            self.publish_status(env);
        }
    }

    pub(crate) fn trigger_restart(&mut self) {
        // The restart only belongs to a settled tag-present state: from
        // `CheckPresence` it would fight the presence poll, and from
        // `TagAbsent` it would restart discovery just to poll again.
        if !self.in_state(St::TagPresent) || self.in_state(St::CheckPresence) {
            return;
        }
        // `restartChan` is a size-1 channel: a request already pending is not
        // queued twice.
        if !self.queue.contains(&Ev::Restart) {
            self.queue.push_back(Ev::Restart);
        }
    }

    pub(super) fn check_init_complete(&mut self, env: &mut Env) {
        if self.init_complete_sent {
            return;
        }
        if self.init_vehicle && self.init_seatbox {
            self.init_complete_sent = true;
            self.send(Ev::InitComplete, env);
        }
    }

    // --------------------------------------------------------- vehicle/seatbox

    pub fn handle_vehicle_state_change(&mut self, new_state: VehicleState, env: &mut Env) {
        self.init_vehicle = true;
        let old = self.vehicle_state;
        self.vehicle_state = new_state;
        self.refresh_vehicle_evidence(Some(new_state));
        if old == VehicleState::ReadyToDrive
            && new_state != VehicleState::ReadyToDrive
            && !self.seatbox_closed
            && self.latched_seatbox_closed
        {
            self.latched_seatbox_closed = false;
            if self.in_state(St::TagPresent) {
                self.trigger_restart();
            }
        }
        if old != VehicleState::ReadyToDrive && new_state != VehicleState::ReadyToDrive {
            self.data.empty_or_0_data = 0;
        }
        self.check_init_complete(env);
        self.drain(env);
    }

    pub fn handle_seatbox_lock_change(&mut self, closed: bool, env: &mut Env) {
        self.init_seatbox = true;
        self.seatbox_closed = closed;
        let old_latch = self.latched_seatbox_closed;
        self.latched_seatbox_closed =
            next_latched_seatbox_closed(self.vehicle_state, old_latch, closed);
        let latch_closed = self.latched_seatbox_closed;
        let latch_changed = latch_closed != old_latch;

        if self.role == Role::Active {
            let new_enabled = if env.live.effective_keep_active() {
                true
            } else {
                latch_closed
            };
            if self.enabled != new_enabled {
                self.enabled = new_enabled;
                if !latch_changed && self.in_state(St::TagPresent) {
                    self.trigger_restart();
                }
            }
        }
        if self.vehicle_state != VehicleState::ReadyToDrive || !latch_closed {
            self.data.empty_or_0_data = 0;
        }
        if !latch_closed && old_latch {
            self.queue.push_back(Ev::SeatboxOpened);
        } else if latch_closed && !old_latch {
            self.queue.push_back(Ev::SeatboxClosed);
        }
        self.check_init_complete(env);
        self.drain(env);
    }

    pub fn set_role(&mut self, role: Role) {
        if self.role != role {
            log::info!("battery {}: role {:?} -> {:?}", self.index, self.role, role);
        }
        self.admission
            .lock()
            .configure(self.index, role == Role::Active);
        self.role = role;
        self.enabled = role == Role::Active;
    }
}
